"""Kiln 矢量验收。运行：python -I tools/kiln016.py --cli target/release/kiln-cli.exe --qpdf qpdf"""
import argparse
import json
import re
import shutil
import statistics
import subprocess
import sys
from pathlib import Path

parser = argparse.ArgumentParser()
parser.add_argument('--cli', type=Path, required=True)
parser.add_argument('--qpdf', required=True)
parser.add_argument('--deps', type=Path)
parser.add_argument('--artboard', type=Path, default=Path('../artboard'))
parser.add_argument('--out', type=Path, default=Path('target/qa016'))
parser.add_argument('--only', type=int, nargs='+')
parser.add_argument('--compare-old', action='store_true')
a = parser.parse_args()
a.qpdf = str(Path(shutil.which(a.qpdf) or a.qpdf).resolve(strict=True))
a.cli = a.cli.resolve(strict=True)
if a.deps:
    sys.path.insert(0, str(a.deps.resolve()))
import numpy as np
from PIL import Image
import pikepdf
import pypdfium2 as pdfium
from skimage import data
from skimage.metrics import structural_similarity

long_text = ''.join(chr(i) for i in range(0x4e00, 0x4f04))
svg = '''<svg viewBox="0 0 250 100" width="500" height="200" style="color:#037d81"><path d="M10 50L241 50" fill="none" stroke="currentColor" stroke-width="4"/><circle cx="50" cy="50" r="40" fill="currentColor"/><rect x="150" y="10" width="80" height="80" rx="8" fill="#da3c58"/></svg>'''
cases = [
    '<div style="height:700px;background:linear-gradient(115deg in oklch,oklch(75% .14 43),color-mix(in oklch,#42abb1,white 15%),#7550de)"><h1>色彩研究</h1></div>',
    '<div style="margin:100px 65px;transform:rotate(-11deg);transform-origin:10% 60%;background:#fbe152;padding:32px"><h1 style="transform:skewX(12deg) scale(.93)">STUDIO 版式</h1><p style="background:#bc2040;color:white;transform:rotate(30deg)">设计实验</p></div>',
    '<section style="overflow:hidden;border-radius:30px 72px 35px 5px;width:480px;height:590px;margin:54px"><img src="photo.png" style="display:block;width:480px;height:380px;object-fit:cover;object-position:70% 25%"><div style="height:240px;background:linear-gradient(90deg,#0034,#063a),url(photo.png) center/cover"></div></section>',
    '<article data-group="Diagram" style="margin:32px;background:#e0f4fd;padding:12px"><h1>流程</h1>'+svg+'<img width="500" height="200" src="icon.svg"></article>',
    '<style>article:before,article:after{display:block;content:"";width:120px;height:16px;background:#c45}article:after{margin-left:230px}</style><article style="margin:60px;padding:40px;border:4px dashed #306778;box-shadow:10px 8px 0 #123"><p style="border-left:12px solid #c45;border-bottom:3px solid #123;padding:24px">入场券 017</p></article>',
    '<section style="writing-mode:vertical-rl;font:64px KaiTi,serif;line-height:1.6;margin:42px 120px">山水有相逢<br>云深不知处<div style="background:#a32929;color:white;font:30px KaiTi;padding:12px">山川</div></section>',
    '''<link rel="stylesheet" href="poster.css"><style>
    h1{font-family:Round;font-weight:700;font-variation-settings:'BEVL' 90;text-shadow:5px 5px 0 #f0cb55}
    p{font:500 52px/1.4 Agile;margin:24px 32px;font-variation-settings:'wdth' 90,'slnt' 8,'SRIF' 1}
    </style><h1>设计发布会</h1><h1 style="font-variation-settings:'BEVL' 1">设计发布会</h1>
    <p>DESIGN 2026</p><p style="font-variation-settings:'wdth' 115,'slnt' 0,'SRIF' 0">DESIGN 2026</p>
    <p style="font:italic 54px Arial;font-variation-settings:normal">Shape &amp; Type</p>''',
    '<article style="margin:28px;font:30px/1.65 Microsoft YaHei">'+long_text+'</article>',
    '<section style="height:580px;background:linear-gradient(90deg,#ecc,#bbf);position:relative"><div style="position:absolute;inset:40px 80px;background:#065574;mask-image:linear-gradient(black,transparent)"></div><div style="position:absolute;inset:180px 120px;backdrop-filter:blur(6px);background:#fffd;border-radius:32px"></div><h1 style="position:absolute;top:200px;left:110px">玻璃</h1></section>',
    '<header data-layer="Heading"><h1>双面画板</h1></header><section data-layer="Cards" style="margin:42px"><div data-group="Article" style="opacity:.72;background:#a0d6d6;padding:36px"><p>画板正面</p><p>纸张规格 A4</p></div></section>',
]

def inspect(obj, counts):
    stack = []
    resources = obj.Resources
    for args, op in pikepdf.parse_content_stream(obj):
        op = str(op)
        if op in ('q', 'BT', 'BDC', 'BMC'):
            stack.append({'q':'Q','BT':'ET'}.get(op,'EMC'))
        if op in ('Q','ET','EMC'):
            assert stack and stack.pop()==op, op
        kind = {'gs':'/ExtGState','Do':'/XObject','Tf':'/Font','sh':'/Shading','scn':'/Pattern','SCN':'/Pattern'}.get(op)
        name = args[-1] if args else None
        if op in ('scn','SCN') and not isinstance(name,pikepdf.Name): kind=None
        if op in ('cs','CS') and str(name) not in ('/DeviceGray','/DeviceRGB','/DeviceCMYK','/Pattern'):
            assert str(name) in resources['/ColorSpace'],name
        if op=='BDC' and str(args[0])=='/OC': kind='/Properties'
        if kind:
            if op=='Tf': name=args[0]
            entry=resources[kind][str(name)]
            assert entry.is_indirect,(name,kind)
            if op=='Do':
                if entry.Subtype=='/Form':
                    counts['forms']+=1
                    inspect(entry,counts)
                else:
                    counts['images']+=1
                    counts['masked']+=int('/SMask' in entry)
            if op=='Tf' and entry.Subtype=='/Type0':
                assert re.match(r'^/[A-Z]{6}\+',str(entry.BaseFont)),entry.BaseFont
                descriptor=entry.DescendantFonts[0].FontDescriptor
                assert descriptor.FontName==entry.BaseFont and len(descriptor.FontBBox)==4
                assert descriptor.FontBBox[2]>descriptor.FontBBox[0] and descriptor.FontBBox[3]>descriptor.FontBBox[1]
                assert descriptor.Ascent>descriptor.Descent and ('/FontFile2' in descriptor or '/FontFile3' in descriptor)
                if 'instances' in counts:
                    import hashlib, io
                    from fontTools.ttLib import TTFont
                    family=str(entry.BaseFont).split('+',1)[1]
                    if family in counts['instances']:
                        font=TTFont(io.BytesIO(descriptor.FontFile2.read_bytes()))
                        assert 'fvar' not in font, '未实例化的可变字体'
                        digest=hashlib.sha256(font.reader['glyf']).hexdigest()
                        if digest not in counts['instances'][family]:counts['instances'][family].append(digest)
                cm=entry.ToUnicode.read_bytes()
                blocks=re.findall(rb'(\d+) beginbfchar(.*?)endbfchar',cm,re.S)
                assert blocks and len(blocks)==cm.count(b'beginbfchar')==cm.count(b'endbfchar')
                for size,block in blocks:
                    assert 0<int(size)<=100 and int(size)==len(re.findall(rb'<\w+>\s*<\w+>',block))
        if op in ('c','l'): counts['paths']+=1
    assert not stack,stack

def run(i,body):
    d=a.out/str(i);d.mkdir(parents=True,exist_ok=True)
    w,h=(794,1123) if i==10 else (640,1260 if i==8 else 800)
    if i==3: Image.fromarray(data.coffee()).save(d/'photo.png')
    if i==4:(d/'icon.svg').write_text(svg.replace('<svg ','<svg xmlns="http://www.w3.org/2000/svg" '),encoding='utf8')
    if i==7:
        css=''
        for family,folder in [('Round','alimama-fangyuanti'),('Agile','alimama-agile')]:
            source=next((a.artboard/'fonts'/folder).glob('*.ttf'))
            shutil.copyfile(source,d/(family+'.ttf'))
            weight='200 700' if family=='Round' else '100 700'
            css+='@font-face{font-family:'+family+';font-weight:'+weight+';src:url('+family+'.ttf)}\n'
        (d/'poster.css').write_text('@import "fonts.css";',encoding='utf8');(d/'fonts.css').write_text(css,encoding='utf8')
    pages=[]
    for j in range(2 if i==10 else 1):
        f=d/f'{j}.html';pages.append(f)
        f.write_text('<!doctype html><meta charset="utf-8"><style>*{box-sizing:border-box}body{margin:0;overflow:hidden;background:#fff;color:#182f38;font:36px Microsoft YaHei}h1{font-size:64px;margin:0;padding:32px}</style><body>'+body.replace('画板正面','画板背面' if j else '画板正面'),encoding='utf8')
    def export(path,src,mode):
        cmd=[a.cli,'export','--engine','browser','--width',str(w),'--height',str(h),'--output',path]
        for f in src:cmd+=['--source',f]
        if mode:cmd+=['--vector',mode]
        result=subprocess.run(cmd,capture_output=True,timeout=120)
        if result.returncode:raise RuntimeError(result.stderr.decode('utf8','replace')[-500:])
        return json.loads(result.stdout)
    if i==7:
        # 两份字体都能显示这些汉字，必须按声明范围分配，不能依赖缺字回退。
        for alias,folder in [('base','dingtalk-jinbuti'),('patch','douyin-sans')]:
            shutil.copyfile(next((a.artboard/'fonts'/folder).glob('*.ttf')),d/(alias+'.ttf'))
        split=d/'ranges.html'
        split.write_text('''<!doctype html><meta charset="utf-8"><style>
        @font-face{font-family:Mixed;src:url(base.ttf);unicode-range:U+4E00-9FFF}
        @font-face{font-family:Mixed;src:url(patch.ttf);unicode-range:U+8B??,U+4F1A}
        body{font:64px Mixed}</style>设计发布会''',encoding='utf8')
        for ext in ('ai','pdf'):
            out=d/('ranges.'+ext)
            report=export(out,[split],'dom-v2')
            subprocess.run([a.qpdf,'--check',out],check=True,stdout=subprocess.DEVNULL)
            with pikepdf.open(out) as doc:
                actual={}
                for _,font in doc.pages[0].Resources.Font.items():
                    name=str(font.BaseFont).split('+')[-1]
                    blocks=re.findall(rb'beginbfchar(.*?)endbfchar',font.ToUnicode.read_bytes(),re.S)
                    pairs=[v for blk in blocks for v in re.findall(rb'<[0-9A-F]{4}>\s*<([0-9A-F]{4})>',blk)]
                    actual[name]={chr(int(v,16)) for v in pairs if int(v,16)}
                assert actual=={'DingTalk-JinBuTi':set('发布'),'DOUYINSANSBOLD-GB':set('设计会')},actual
                assert not report['warnings'],report
    browser=[]
    for j,f in enumerate(pages):
        path=d/f'browser{j}.png';export(path,[f],None);browser.append(np.asarray(Image.open(path).convert('RGB')))
    rows=[]
    for ext,mode in [('ai','dom-v2'),('pdf','dom-v2')]+([('ai','dom')] if a.compare_old else []):
        path=d/(mode+'.'+ext);info=export(path,pages,mode)
        subprocess.run([a.qpdf,'--check',path],check=True,stdout=subprocess.DEVNULL)
        with pikepdf.open(path) as pdf, pdfium.PdfDocument(str(path)) as rendered:
            assert len(pdf.pages)==len(pages)==len(rendered)
            for j,page in enumerate(pdf.pages):
                counts=dict(forms=0,paths=0,images=0,masked=0)
                if mode=='dom-v2':
                    assert '/Info' in pdf.trailer and '/CropBox' in page.obj
                    if i==7:counts['instances']={'AlimamaFangYuanTiVF-Thin':[], 'AlimamaAgileVF-Thin':[]}
                    inspect(page,counts)
                    if i==7:
                        # 两行使用相同字符与字重，仅非字重轴不同；必须画出两套不同轮廓。
                        assert all(len(v)==2 for v in counts['instances'].values()),counts['instances']
                        assert not info['warnings'] and not counts['images'],info
                    if i==4:assert counts['paths']>0 and not counts['images']
                    if i==9:assert counts['masked']>=2
                    if i==8:assert ''.join(rendered[j].get_textpage().get_text_bounded().split())==long_text
                    if i==10:assert len(pdf.Root.OCProperties.OCGs)==3 and counts['forms']>=3
                im=rendered[j].render(scale=1).to_pil().convert('RGB');im.save(d/f'{mode}-{ext}-{j}.png');rgb=np.asarray(im)
                ref=browser[j];mae=float(np.abs(rgb.astype(float)-ref).mean());ssim=float(structural_similarity(ref,rgb,channel_axis=2,data_range=255))
                rows.append(dict(case=i,mode=mode,format=ext,page=j,ssim=ssim,mae=mae,warnings=info['warnings'],**counts))
    return rows

rows=[];errors=[]
for i,body in enumerate(cases,1):
    if a.only and i not in a.only:continue
    try:
        result=run(i,body);rows+=result
        print(i,[(r['mode'],r['format'],round(r['ssim'],5),round(r['mae'],3),r['warnings']) for r in result],flush=True)
    except Exception as e:
        import traceback
        traceback.print_exc();errors.append((i,repr(e)))
(a.out/'results.json').write_text(json.dumps(dict(rows=rows,errors=errors),indent=2,ensure_ascii=False),encoding='utf8')
failed=bool(errors)
for ext in ('ai','pdf'):
    new=[r for r in rows if r['mode']=='dom-v2' and r['format']==ext]
    if not new:
        failed=True
        continue
    minimum=min(r['ssim'] for r in new)
    median=statistics.median(r['mae'] for r in new)
    print(ext, 'pages',len(new),'min SSIM',minimum,'median MAE',median,flush=True)
    failed |= not (minimum>=.96 and median<=3.5)
if failed:sys.exit(1)
