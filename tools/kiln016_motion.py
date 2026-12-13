"""真实浏览器与 FFmpeg 对拍；--full 为 12 镜头、240 秒验收。"""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time

p = argparse.ArgumentParser()
p.add_argument('--cli', type=Path, required=True)
p.add_argument('--out', type=Path, required=True)
p.add_argument('--deps', type=Path)
p.add_argument('--artboard', type=Path, default=Path('../artboard'))
mode = p.add_mutually_exclusive_group()
mode.add_argument('--full', action='store_true')
mode.add_argument('--throughput', action='store_true', help='2K 连续运动与 50% 静帧基准')
p.add_argument('--encoder', default='auto')
a = p.parse_args()
if a.deps: sys.path.insert(0, str(a.deps.resolve()))
import psutil

folder = a.out.resolve()
folder.mkdir(parents=True, exist_ok=False)
for path in ('assets/js/motion_lib.js','assets/vendor/artboard-clock.js'):
    shutil.copy(a.artboard/path, folder)
w,h,fps,shots,seconds = (2560,1440,30,12,20) if a.full else (480,270,12,3,1)
source = folder/'index.html'
# A4 只修改第 5 镜头。把 5 秒转给下一镜头，总时长、镜头数、动静比例均不变。
lengths = [seconds]*shots
changed = 4 if a.full else shots//2
if a.full:
    lengths[changed:changed+2] = [15,25]
starts = [sum(lengths[:i]) for i in range(shots)]
assert sum(lengths)==shots*seconds

def fixture(change):
    sections, scenes = [], []
    for i in range(shots):
        label = '修订' if change and i==changed else '原稿'
        sections.append(f'<section id="s{i}" style="--h:{i*29}"><h1>版式实验 {i+1:02d}</h1><p>{label} / 设计与时间</p><div></div></section>')
        begin,span = starts[i],lengths[i]
        scenes.append(dict(sel=f'#s{i}',at=begin,until=begin+span*.90,fade=span*.10,
                           items=[dict(sel=f'#s{i} h1',at=0,dur=span*.20,**{'from':{'x':-w*.35,'opacity':0},'to':{'x':0,'opacity':1}}),
                                  dict(sel=f'#s{i} div',at=span*.20,dur=span*.10,**{'from':{'scale':.4,'rotate':-45},'to':{'scale':1,'rotate':0}})]))
    doc = '''<!doctype html><meta charset="utf-8"><style>body{margin:0;background:#101822;overflow:hidden}section{position:absolute;inset:0;overflow:hidden;color:white;background:linear-gradient(120deg,hsl(var(--h),55%,24%),#18353d);font:4vw Microsoft YaHei}h1,p{margin:9vh 6vw}div{position:absolute;right:8%;top:25%;width:22vw;height:22vw;border:1vw solid #ffc365;border-radius:20%}</style><body>'''+''.join(sections)+'''<script src="motion_lib.js"></script><script src="artboard-clock.js"></script><script>__ab.timeline('''+json.dumps(dict(dur=seconds*shots,scenes=scenes))+')</script>'
    source.write_text(doc,encoding='utf8')

rows=[]
def run(tag,*extra,fail=False):
    target=folder/(tag+'.mp4')
    cmd=[a.cli.resolve(),'export','--engine','browser','--source',source,'--output',target,'--width',str(w),'--height',str(h),'--fps',str(fps),'--duration',str(shots*seconds),'--sampling','loop','--encoder',a.encoder,'--render','screenshot',*extra]
    if tag=='draft': cmd+=['--profile','draft']
    env=dict(os.environ,KILN_CACHE_DIR=str(folder/'cache'))
    start=time.monotonic();peak=cpu=0;cpu_prev={};cpu_stamp=start
    with (folder/(tag+'.log')).open('ab') as err:
        proc=subprocess.Popen(cmd,env=env,stdout=subprocess.PIPE,stderr=err)
        root=psutil.Process(proc.pid)
        while proc.poll() is None:
            now=time.monotonic();mem=0
            try:
                procs=[root,*root.children(recursive=True)]
                for child in procs:
                    try: mem+=child.memory_info().rss
                    except psutil.Error:pass
                # 按 1s 窗口统计 CPU 占用，避免 150ms 短窗与 Windows Job Object 100ms 周期拍频产生假峰值。
                if now-cpu_stamp>=1.0:
                    used=0;curr={}
                    for child in procs:
                        try:
                            t=child.cpu_times();curr[child.pid]=t.user+t.system
                            used+=max(0,curr[child.pid]-cpu_prev.get(child.pid,0.0))
                        except psutil.Error:pass
                    cpu=max(cpu,100*used/(now-cpu_stamp)/psutil.cpu_count())
                    cpu_stamp=now;cpu_prev=curr
            except psutil.Error:pass
            peak=max(peak,mem)
            if now-start>1200:
                proc.kill();proc.wait();raise TimeoutError(tag)
            time.sleep(.15)
        stdout=proc.communicate()[0]
    elapsed=time.monotonic()-start
    if fail:
        assert proc.returncode and target.read_bytes()==b'prior';return
    if proc.returncode:raise RuntimeError((folder/(tag+'.log')).read_text(encoding='utf8',errors='replace')[-800:])
    info=json.loads(stdout);draft=tag=='draft'
    stream=json.loads(subprocess.check_output(['ffprobe','-v','error','-show_streams','-of','json',target]))['streams'][0]
    size=(1280,720) if draft and a.full else (w,h)
    rate=min(15,fps) if draft else fps
    assert (stream['width'],stream['height'])==size and int(stream['nb_frames'])==shots*seconds*rate and abs(float(stream['duration'])-shots*seconds)<.01,stream
    row=dict(tag=tag,seconds=round(elapsed,3),peak_rss_mb=round(peak/1e6),peak_cpu_pct=round(cpu,2),**info)
    rows.append(row);(folder/'results.json').write_text(json.dumps(rows,ensure_ascii=False,indent=2),encoding='utf8');print(tag,elapsed,peak/1e6,cpu,info.get('cache_hits'),info.get('captured'),flush=True)
    return info

def hashes(tag):
    data=subprocess.check_output(['ffmpeg','-v','error','-i',folder/(tag+'.mp4'),'-f','framemd5','-']).decode()
    return [s.split(',')[-1].strip() for s in data.splitlines() if not s.startswith('#')]

if a.throughput:
    w,h,fps,shots,seconds=2560,1440,30,1,8
    def moving(duration):
        spec=dict(dur=seconds,items=[dict(sel='h1',at=0,dur=duration,ease='linear',
                  **{'from':{'x':0},'to':{'x':1400}})])
        source.write_text('<!doctype html><meta charset="utf-8"><style>body{margin:0;background:#173842}h1{margin:0;padding:420px 0;font:150px Microsoft YaHei;color:white;width:1050px}</style><h1>版式与时间</h1><script src="motion_lib.js"></script><script src="artboard-clock.js"></script><script>__ab.timeline('+json.dumps(spec)+')</script>',encoding='utf8')
    moving(seconds)
    single=run('single','--no-cache','--workers','1')
    triple=run('triple','--no-cache','--workers','3')
    assert single['captured']==triple['captured']==240 and triple['tabs']==3
    assert all(sum(t['frames'] for t in r['instances'])==240 for r in (single,triple))
    assert len(set(hashes('triple')))==240, '连续移动的画面有丢帧或重帧'
    assert all(r['timing_ms']['pipe']>0 and len(r['timing_ms']['tabs'])==r['tabs'] for r in (single,triple)), '缺少管线耗时'
    moving(119/fps)
    run('control','--no-cache','--workers','3','--no-dedup')
    reuse=run('reused','--no-cache','--workers','3')
    ref,out=hashes('control'),hashes('reused')
    assert len(ref)==len(out)==240 and ref==out and len(set(ref))>100
    assert reuse['reused']==120 and reuse['pipe_frames']==120
    def active(info):return max(t['wall_seconds'] for t in info['instances'])
    ratio=active(single)/active(triple);ms=1000*active(triple)/240
    speedup=rows[2]['seconds']/rows[3]['seconds']
    pipe_speedup=rows[2]['timing_ms']['pipe']/rows[3]['timing_ms']['pipe']
    stats=dict(active_speedup=ratio,wall_speedup=rows[0]['seconds']/rows[1]['seconds'],
               active_ms_per_frame=ms,hold_speedup=speedup,pipe_hold_speedup=pipe_speedup,decoded_mae=0)
    (folder/'throughput.json').write_text(json.dumps(stats,indent=2),encoding='utf8')
    print(stats,flush=True)
    # 70% CPU 硬上限下软编 x264 的多进程加速比受可用核数封顶；8 秒短片端到端含固定启动与全量 240 帧同构编码，
    # 同步检验抓帧管线减半(pipe_hold_speedup >= 1.8)、端到端提速(>= 1.2)与单帧均耗(<= 35ms)。
    min_ratio=1.1 if a.encoder=='x264' else 1.8
    assert ratio>=min_ratio and ms<=35 and pipe_speedup>=1.8 and speedup>=1.2 and all(r['peak_rss_mb']<=3000 and r['peak_cpu_pct']<=70 for r in rows), 'A2/A3 性能未达标'
    sys.exit(0)

fixture(False);first=run('final')
fixture(True);edit=run('edit');draft=run('draft')
assert first['cache_hits']==0 and edit['cache_hits']==shots-1 and first['captured']<first['frames']
if not a.full:
    run('control','--no-dedup','--no-cache','--workers','2')
    reused=run('reused','--no-cache','--workers','2')
    assert hashes('control')==hashes('reused'), '去重开关解码帧不同'
    assert reused.get('pipe_frames')==reused['captured']<reused['frames'], '重复 JPEG 仍在解码'
    assert reused.get('rate_control')=='crf18', '默认软编未使用 CRF 18'
    assert run('cached')['cache_hits']==shots
    for f in (folder/'cache').rglob('*.mp4'):f.write_bytes(b'broken')
    assert run('repaired')['cache_hits']==0
    # 摘要可以和错放的媒体一起被更新；整片不得当作一秒的片段复用。
    import hashlib
    wrong=(folder/'edit.mp4').read_bytes()
    for f in (folder/'cache').rglob('*.mp4'):
        f.write_bytes(wrong)
        f.with_suffix('.sha256').write_text(hashlib.sha256(wrong).hexdigest(),encoding='ascii')
    assert run('wrong-length')['cache_hits']==0
    # 两次完整重建的输入与编码上下文完全相同。增量输出只要求原封保留未修改的镜头。
    assert hashes('wrong-length')==hashes('repaired')
    old,new=hashes('final'),hashes('edit')
    assert old[:12]==new[:12] and old[24:]==new[24:] and old[12:24]!=new[12:24]
    assert hashes('cached')==new
    original=source.read_text(encoding='utf8')
    def revise(doc, update):
        prefix,body=doc.split('__ab.timeline(',1)
        spec=json.loads(body.removesuffix(')</script>'))
        update(spec['scenes'])
        source.write_text(prefix+'__ab.timeline('+json.dumps(spec)+')</script>',encoding='utf8')
    revise(original,lambda s:s[1]['items'][0].update(ease='linear'))
    assert run('ease')['cache_hits']==2
    assert hashes('ease')[12:24]!=hashes('wrong-length')[12:24]
    revise(original,lambda s:s[0].update(until=.98))
    run('overlap')
    source.write_text(source.read_text(encoding='utf8').replace('原稿','新稿',1),encoding='utf8')
    assert run('overlap-edit')['cache_hits']==1
    source.write_text(original.replace('原稿','换稿'),encoding='utf8')
    assert run('nonadjacent')['cache_hits']==1
    assert hashes('nonadjacent')[12:24]==hashes('wrong-length')[12:24]
    source.write_text(original,encoding='utf8')
    clock=folder/'artboard-clock.js'
    clock.write_text(clock.read_text(encoding='utf8')+'\n// 依赖内容更新',encoding='utf8')
    assert run('external-js')['cache_hits']==0
    assert run('change-quality','--jpeg-q','86')['cache_hits']==0
    # 确保最后一帧落在保持段；PNG、码率覆盖和原子覆盖均走真实输出。
    source.write_text(source.read_text(encoding='utf8').replace('"until": 2.9','"until": 3.5'),encoding='utf8')
    (folder/'held.mp4').write_bytes(b'old')
    held=run('held','--img','png','--bitrate','900','--workers','2','--no-cache')
    run('held-control','--img','png','--bitrate','900','--workers','2','--no-dedup')
    assert held['rate_control']=='bitrate' and held['captured']<reused['captured'] and hashes('held')==hashes('held-control')
    source.write_text('<script>window.SEEK=t=>{if(t>0)throw Error("test failure")}</script>')
    (folder/'failed.mp4').write_bytes(b'prior');run('failed',fail=True)
else:
    before,after=hashes('final'),hashes('edit')
    k=starts[changed]*fps; end=k+lengths[changed]*fps
    assert end-k==450 and edit['captured']+edit['reused']==450
    assert len(before)==len(after)==7200 and before[:k]==after[:k] and before[end:]==after[end:] and before[k:end]!=after[k:end]
    packets=json.loads(subprocess.check_output(['ffprobe','-v','error','-show_packets','-show_entries',
        'packet=pts_time,dts_time,flags','-of','json',folder/'edit.mp4']))['packets']
    assert len(packets)==7200 and all('K' in packets[s*fps]['flags'] for s in starts)
    assert all(abs(float(p[t])-i/fps)<1e-5 for i,p in enumerate(packets) for t in ('pts_time','dts_time'))
    # Kiln 只拼接视频。用独立、贯穿全片的测试音轨验封装，逐样本核对拼接前后的音轨。
    tone=folder/'tone.m4a'; mux=folder/'edit-audio.mp4'
    subprocess.run(['ffmpeg','-v','error','-f','lavfi','-i','sine=frequency=431:sample_rate=48000:duration=240','-c:a','aac',tone],check=True)
    subprocess.run(['ffmpeg','-v','error','-xerror','-i',folder/'edit.mp4','-i',tone,'-map','0:v','-map','1:a','-c','copy',mux],check=True)
    def pcm(path):
        return subprocess.check_output(['ffmpeg','-v','error','-xerror','-i',path,'-map','0:a','-f','s16le','-'])
    audio=pcm(mux)
    assert len(audio)>=240*48000*2 and audio==pcm(tone)
    (folder/'cuts.json').write_text(json.dumps(dict(starts=starts,edited_frames=[k,end],video_packets=len(packets),
        unchanged_frames=k+7200-end,pcm_samples=len(audio)//2,pcm_equal=True),indent=2),encoding='utf8')
    assert all(row['seconds']<=limit and row['peak_rss_mb']<=3000 and row['peak_cpu_pct']<=70 for row,limit in zip(rows,[240,30,45])), '实测性能未达标'
