"""真实 CLI 边界：取消、WebCodecs、混合内容、整屏/窄带截图与并发缓存。"""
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
p.add_argument('--only', choices=['cancel','canvas','strip','cache'])
a = p.parse_args()
if a.deps: sys.path.insert(0, str(a.deps.resolve()))
import psutil

root = a.out.resolve()
root.mkdir(parents=True,exist_ok=False)
source = root/'index.html'
for rel in ('assets/js/motion_lib.js','assets/vendor/artboard-clock.js'):
    shutil.copy(a.artboard/rel,root)
env = dict(os.environ,KILN_CACHE_DIR=str(root/'cache'))
result = {}

def command(tag, render='screenshot', duration=2, size=(480,270), extra=()):
    return [a.cli.resolve(),'export','--source',source,'--engine','browser','--output',root/(tag+'.mp4'),
            '--width',str(size[0]),'--height',str(size[1]),'--duration',str(duration),'--fps','12',
            *([] if '--wall' in extra else ['--sampling','loop']),'--encoder','x264','--render',render,*extra]

def hashes(tag):
    data=subprocess.check_output(['ffmpeg','-v','error','-xerror','-i',root/(tag+'.mp4'),'-f','framemd5','-'])
    return [line.split(b',')[-1] for line in data.splitlines() if not line.startswith(b'#')]

def run(tag, **kwargs):
    dest = root/(tag+'.mp4')
    dest.write_bytes(b'old')
    r = subprocess.run(command(tag,**kwargs),env=env,capture_output=True,timeout=90)
    (root/(tag+'.log')).write_bytes(r.stderr)
    if r.returncode:
        assert dest.read_bytes()==b'old'
        raise RuntimeError(r.stderr.decode('utf8','replace')[-800:])
    data=json.loads(r.stdout)
    assert data['bytes']==dest.stat().st_size and data['frames']==24
    info=json.loads(subprocess.check_output(['ffprobe','-v','error','-show_streams','-of','json',dest]))['streams'][0]
    assert info['codec_name']=='h264' and int(info['nb_frames'])==24 and abs(float(info['duration'])-2)<.001
    assert (info['width'],info['height'])==kwargs.get('size',(480,270))
    result[tag]=data
    print(tag,data['engine'],data.get('cache_hits'),data.get('capture_rect'),flush=True)
    return data

def cancel():
    source.write_text('<body style="margin:0"><script>window.SEEK=t=>document.body.style.background=`rgb(${t*25},0,0)`</script>')
    for tag,extra in [('seek-cancel',[]),('wall-cancel',['--wall','--no-gpu'])]:
        dest=root/(tag+'.mp4');dest.write_bytes(b'old')
        with subprocess.Popen(command(tag,duration=60,size=(1280,720),extra=extra),env=env,stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.PIPE) as proc:
            top=psutil.Process(proc.pid); deadline=time.monotonic()+15
            try:
                def is_pipe_ffmpeg(c):
                    try:
                        return c.is_running() and 'ffmpeg' in c.name().lower() and 'image2pipe' in c.cmdline()
                    except psutil.Error:
                        return False
                while True:
                    children=top.children(recursive=True)
                    if any(is_pipe_ffmpeg(c) for c in children): break
                    assert time.monotonic()<deadline and proc.poll() is None,tag
                    time.sleep(.05)
                time.sleep(.3)
                start=time.monotonic();out,err=proc.communicate(b'q\n',timeout=6)
                assert proc.returncode==130 and b'"cancelled":true' in err,(proc.returncode,err[-500:])
                assert dest.read_bytes()==b'old' and not list(root.glob('.kiln-*'))
                _, still = psutil.wait_procs([c for c in children if c.is_running()], timeout=0.5)
                alive=[c.pid for c in still if c.is_running()]
                assert not alive,alive
                result[tag]=dict(exit=proc.returncode,seconds=time.monotonic()-start,children=len(children))
                print(tag,result[tag],flush=True)
            finally:
                if proc.poll() is None: proc.kill()

def canvas():
    doc='''<!doctype html><style>body{margin:0}canvas{display:block}</style><canvas width="480" height="270"></canvas><script>
    const c=document.querySelector('canvas').getContext('2d');window.SEEK=t=>{c.fillStyle='#214e76';c.fillRect(0,0,480,270);c.fillStyle='#ffcc00';c.fillRect(t*160,40,80,110)};SEEK(0)</script>'''
    source.write_text(doc)
    try:
        d=run('canvas',render='webcodecs')
    except RuntimeError as e:
        if not any(code in str(e) for code in ('no-webcodecs','encoder-unsupported','No hardware encoder')): raise
        result['unavailable']=str(e);print('webcodecs unavailable',e,flush=True)
    else:
        assert d['engine']=='browser-anim-webcodecs' and len(set(hashes('canvas')))==24
    if 'no-webcodecs' not in result.get('unavailable',''):
        soft=run('canvas-soft',render='webcodecs',extra=['--no-gpu'])
        assert soft['engine']=='browser-anim-webcodecs' and len(set(hashes('canvas-soft')))==24
        assert 'prefer-software' in soft['encoder']
    source.write_text(doc+'<span style="position:absolute;top:8px;color:white">Caption</span>')
    d=run('mixed',render='auto')
    assert d['engine']=='browser-anim' and len(set(hashes('mixed')))==24

def strip():
    doc='''<!doctype html><style>body{margin:0;background:#315c67}p{margin:0;padding:310px 0;font:64px Arial;color:white}</style><p>Vertical bounds</p><script src="motion_lib.js"></script><script src="artboard-clock.js"></script><script>__ab.timeline({"dur":2,"items":[{"sel":"p","at":0,"dur":1,"from":{"x":-80},"to":{"x":350}}]})</script>'''
    for label,style in [('flat',''),('whole','body{background-image:linear-gradient(#315c67,#315c67)}'),('shadow','p{text-shadow:0 300px red}'),('rotate','')]:
        s=doc.replace('</style>',style+'</style>')
        if label=='rotate': s=s.replace('"x":350','"rotate":135')
        source.write_text(s)
        d=run(label,size=(1280,720),extra=['--workers','2'])
        if label=='flat':
            assert d.get('capture_rect') and d['capture_rect'][3]<720, '简单横移仍逐帧传输整屏'
        else: assert d.get('capture_rect') is None, label
    ref=hashes('whole')
    assert len(ref)==24 and len(set(ref))>=10 and ref==hashes('flat')
    assert hashes('shadow')!=ref and hashes('rotate')!=ref

def cache():
    # 独立场景共用 CSS、字体和一张背景图。每次都原地替换资源，文件名不变。
    css=root/'shared.css'; font=root/'headline.ttf'; icon=root/'bg.svg'
    css.write_text("@font-face{font-family:localtest;src:url(headline.ttf)}body{margin:0;background:url(bg.svg)}section{position:absolute;inset:0;font:48px localtest}")
    def svg(color):
        icon.write_text(f'<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64"><rect width="64" height="64" fill="{color}"/></svg>')
    svg('#eba459')
    def use_font(name):shutil.copyfile(next((a.artboard/'fonts'/name).glob('*.ttf')),font)
    use_font('dingtalk-jinbuti')
    doc='''<!doctype html><meta charset="utf-8"><link rel="stylesheet" href="shared.css"><body><section id="a">镜头一</section><section id="b">镜头二</section><script src="motion_lib.js"></script><script src="artboard-clock.js"></script><script>__ab.timeline({"dur":2,"scenes":[{"sel":"#a","at":0,"until":0.8,"fade":0.2},{"sel":"#b","at":1,"fade":0.2}]})</script>'''
    source.write_text(doc,encoding='utf8')
    jobs=[subprocess.Popen(command(tag),env=env,stdout=subprocess.PIPE,stderr=subprocess.PIPE) for tag in ('cold1','cold2')]
    for job in jobs:
        out,err=job.communicate(timeout=60)
        assert job.returncode==0 and json.loads(out)['segments']==2,err[-450:]
    assert run('shared')['cache_hits']==2
    assert hashes('cold1')==hashes('cold2')==hashes('shared')
    css.write_text(css.read_text()+'section{color:#f00}')
    assert run('css')['cache_hits']==0 and hashes('css')!=hashes('shared')
    svg('#aabbcc')
    assert run('image')['cache_hits']==0 and hashes('image')!=hashes('css')
    use_font('douyin-sans')
    assert run('font')['cache_hits']==0 and hashes('font')!=hashes('image')
    # CSS 加载后清空页面的资源计时记录，外链样式的变化仍须失效。
    source.write_text(doc.replace('<body>', '<body><script>performance.clearResourceTimings()</script>'),encoding='utf8')
    run('cleared')
    css.write_text(css.read_text()+'section{color:#0f0}')
    assert run('cleared-edit')['cache_hits']==0 and hashes('cleared-edit')!=hashes('cleared'), '资源清单缺失时错误命中'
    # 先请求 270 个不同 URL，再加载会影响画面的 CSS，覆盖资源计时缓冲区溢出。
    (root/'empty.js').write_text('// local')
    many=''.join(f'<script src="empty.js?i={i}"></script>' for i in range(270))
    late=root/'late.css';late.write_text('section{color:#abcd12}')
    source.write_text(doc.replace('<body>', '<body>'+many+'''<script>
    window.READY=false;const link=document.createElement('link');link.rel='stylesheet';link.href='late.css';
    link.onload=()=>{window.READY=true};document.head.appendChild(link)</script>'''),encoding='utf8')
    run('many')
    late.write_text('section{color:#3114de}')
    assert run('many-edit')['cache_hits']==0 and hashes('many-edit')!=hashes('many')

for check in (cancel,canvas,strip,cache):
    if not a.only or a.only==check.__name__:
        check()
        (root/'results.json').write_text(json.dumps(result,ensure_ascii=False,indent=2),encoding='utf8')
