(async () => {
  const doc = document, num = s => parseFloat(s) || 0, css = el => getComputedStyle(el);
  const canvas = doc.createElement('canvas');
  canvas.width = canvas.height = 1;
  const ctx = canvas.getContext('2d', {willReadFrequently:true}), colors = new Map();
  function color(s) {
    if (colors.has(s)) return colors.get(s);
    ctx.clearRect(0,0,1,1); ctx.fillStyle='transparent'; ctx.fillStyle=s; ctx.fillRect(0,0,1,1);
    const c = Array.from(ctx.getImageData(0,0,1,1).data);
    colors.set(s,c); return c;
  }
  function split(s, sep=',') {
    let depth=0, q='', start=0; const res=[];
    for(let i=0;i<s.length;i++) {
      const c=s[i];
      if(c==='\\') {i++;continue;}
      if(q) {if(c===q) q='';continue;}
      if(c==='"'||c==="'") q=c;
      else if(c==='(') depth++;
      else if(c===')') depth--;
      else if(!depth && c===sep) {res.push(s.slice(start,i).trim()); start=i+1;}
    }
    return res.concat(s.slice(start).trim()).filter(Boolean);
  }
  const warnings=[], assets=[], urls=new Map(), faces=[], isolated=[], targets=[];
  const unquote = s => s.trim().replace(/^['"]|['"]$/g,'');
  const urlOf = s => unquote(s.slice(4,s.lastIndexOf(')')));
  async function asset(src, base=doc.baseURI) {
    const url=new URL(src,base);
    if(urls.has(url.href)) return urls.get(url.href);
    if(!['data:','blob:'].includes(url.protocol) && url.origin!==location.origin) throw Error('非本地资源');
    const r=await fetch(url); if(!r.ok) throw Error('资源读取失败 '+r.status);
    const blob=await r.blob(); if(blob.size>64*1024*1024) throw Error('资源过大');
    const data=await new Promise((ok,fail)=>{const reader=new FileReader();reader.onload=()=>ok(reader.result);reader.onerror=fail;reader.readAsDataURL(blob);});
    const id=assets.push(data.split(',')[1])-1; urls.set(url.href,id);return id;
  }
  await doc.fonts.ready;
  const loaded = [];
  const weightsOf = value => (value||'400').split(/\s+/).map(v=>v==='bold'?700:num(v)||400);
  const rangesOf = value => {
    if(!value || /^\s*all\s*$/i.test(value)) return [];
    const out = [];
    for(const tok of value.split(',')) {
      const t = tok.trim(); if(!t) continue;
      const m = /^U\+([0-9A-Fa-f?]+)(?:-([0-9A-Fa-f]+))?$/i.exec(t);
      if(!m) continue;
      if(m[2]) out.push([parseInt(m[1],16), parseInt(m[2],16)]);
      else if(m[1].includes('?')) out.push([parseInt(m[1].replace(/\?/g,'0'),16), parseInt(m[1].replace(/\?/g,'F'),16)]);
      else { const v = parseInt(m[1],16); out.push([v, v]); }
    }
    return out;
  };
  const rangeKey = value => rangesOf(value).map(([a,b])=>`${a}-${b}`).join(',');
  for (const face of doc.fonts) {
    if(face.status==='error') warnings.push(`字体加载失败：${face.family} ${face.weight}，浏览器已使用后备字体`);
    if(face.status==='loaded') loaded.push(face);
  }
  async function rules(sheet,base,seen) {
    if(seen.has(sheet)) return;seen.add(sheet);
    let list;try {list=sheet.cssRules;} catch {warnings.push('无法读取跨域样式');return;}
    for(const rule of list) {
      if(rule instanceof CSSImportRule && rule.styleSheet) await rules(rule.styleSheet,rule.styleSheet.href||base,seen);
      else if(rule instanceof CSSFontFaceRule) {
        const s=rule.style, family=unquote(s.fontFamily);
        const weights=weightsOf(s.fontWeight);
        const rkey=rangeKey(s.unicodeRange);
        if(!loaded.some(f=>unquote(f.family).toLowerCase()===family.toLowerCase() &&
          f.style===(s.fontStyle||'normal') && weightsOf(f.weight).join()===weights.join() &&
          (!rkey || rangeKey(f.unicodeRange)===rkey))) continue;
        const urls=split(s.getPropertyValue('src')).filter(v=>v.startsWith('url('));
        for(const url of urls) {
          try {
            const src=unquote(url.match(/^url\((.*?\))(?=\s|$)/)?.[1]?.slice(0,-1)||'');
            if(!src) continue;
            const ref=await asset(src,base);
            faces.push({family,min:weights[0],max:weights[1]||weights[0],italic:/italic|oblique/.test(s.fontStyle),asset:ref,ranges:rangesOf(s.unicodeRange)});break;
          } catch {warnings.push('字体资源不可读：'+family);}
        }
      } else if(rule.cssRules) await rules(rule,base,seen);
    }
  }
  const seen=new Set();for(const s of doc.styleSheets) await rules(s,s.href||doc.baseURI,seen);
  // 将生成内容替换为同样样式的可测量盒，交给浏览器处理绝对定位、换行和字形。
  const originals=[...doc.querySelectorAll('body, body *')].filter(el=>el instanceof HTMLElement);
  const sheet=doc.createElement('style');doc.head.append(sheet);
  for(const el of originals) {
    if(/^(SCRIPT|STYLE|IMG|INPUT|VIDEO|CANVAS|BR)$/.test(el.tagName)) continue;
    for(const side of ['before','after']) {
      const s=getComputedStyle(el,'::'+side);
      if(!s.content || /^(none|normal)$/.test(s.content)||s.display==='none') continue;
      const span=doc.createElement('span');
      for(const key of s) span.style.setProperty(key,s.getPropertyValue(key),'important');
      try {span.textContent=JSON.parse(s.content);} catch {span.textContent=unquote(s.content);}
      el.setAttribute('data-kiln-'+side,'');
      if(side==='before') el.prepend(span); else el.append(span);
    }
  }
  sheet.textContent='[data-kiln-before]::before,[data-kiln-after]::after{content:none!important}';
  const matrices=new Map(), elements=[...doc.querySelectorAll('html,body,body *')].filter(el=>el instanceof HTMLElement||el.tagName==='svg');
  for(const el of elements) {
    const s=css(el); if(s.transform==='none' && s.translate==='none' && s.rotate==='none' && s.scale==='none')continue;
    const tr=new DOMMatrix(s.transform==='none'?undefined:s.transform);
    if(!tr.is2D) warnings.push('3D 变换按二维投影导出');
    const [ox,oy]=s.transformOrigin.split(' ').map(num), [sx,sy]=s.scale.split(' ').map(Number);
    const [tx,ty]=s.translate.split(' ');
    const matrix=new DOMMatrix().translate(length(tx,el.offsetWidth||0),length(ty,el.offsetHeight||0)).rotate(num(s.rotate)).scale(Number.isFinite(sx)?sx:1,sy??(Number.isFinite(sx)?sx:1)).multiply(tr);
    matrices.set(el,{matrix,ox,oy});
  }
  // 同一次布局中测量全部未变换的行和边框；PDF 递归相乘，避免用旋转后的 AABB 反推文本。
  for(const el of matrices.keys()) {
    // 保留非 none 的变换以维持绝对定位后代的包含块。
    el.style.setProperty('transform','matrix(1,0,0,1,0,0)','important');
    for(const k of ['rotate','scale','translate']) el.style.setProperty(k,'none','important');
  }
  const rect = el => {const r=el.getBoundingClientRect();return [r.left+scrollX,r.top+scrollY,r.width,r.height];};
  function length(v,span) {
    if(!v) return 0;
    if(v==='center') return span/2;
    if(v==='right'||v==='bottom')return span;
    if(v.startsWith('calc('))return [...v.matchAll(/([+-]?)\s*([\d.]+)(px|%)/g)].reduce((a,m)=>a+(m[1]==='-'?-1:1)*length(m[2]+m[3],span),0);
    return num(v)*(v.endsWith('%')?span/100:1);
  }
  function radii(s,w,h) {
    const r=['TopLeft','TopRight','BottomRight','BottomLeft'].map(k=>{
      const [a,b]=s['border'+k+'Radius'].split(' ');return [length(a,w),length(b||a,h)];
    });
    const ratio=Math.min(1,w/(r[0][0]+r[1][0]||1),w/(r[2][0]+r[3][0]||1),h/(r[1][1]+r[2][1]||1),h/(r[0][1]+r[3][1]||1));
    return r.map(p=>p.map(x=>x*ratio));
  }
  function fit([x,y,w,h],iw,ih,mode,pos) {
    let a=w,b=h;
    if(/^(cover|contain|none|scale-down)$/.test(mode)) {
      const k=mode==='cover'?Math.max(w/iw,h/ih):mode==='none'?1:Math.min(w/iw,h/ih,mode==='scale-down'?1:Infinity);
      a=iw*k;b=ih*k;
    } else if(mode!=='fill') {
      const [u,v='auto']=split(mode,' ');a=u==='auto'?iw:length(u,w);b=v==='auto'?a*ih/iw:length(v,h);if(u==='auto')a=b*iw/ih;
    }
    const [px,py='50%']=split(pos,' ');return [x+length(px,w-a),y+length(py,h-b),a,b];
  }
  async function image(src,box,mode,pos,radii) {
    const img=new Image();img.src=src;await img.decode();
    const draw=fit(box,img.naturalWidth,img.naturalHeight,mode,pos);
    const ref=await asset(img.src);
    return {kind:'image',rect:draw,asset:ref,clip:{rect:box,radii},svg:/\.svg(?:$|[?#])|^data:image\/svg/i.test(img.src)};
  }
  function shadow(s) {
    return split(s).filter(v=>v!=='none'&&!v.includes('inset')).map(v=>{
      const parts=split(v,' '), c=parts.find(t=>CSS.supports('color',t));
      const [dx,dy,blur=0,spread=0]=parts.filter(t=>t!==c).map(num);return {dx,dy,blur,spread,color:color(c)};
    }).reverse();
  }
  function gradient(v,[x,y,w,h]) {
    const radial=v.startsWith('radial'), parts=split(v.slice(v.indexOf('(')+1,-1));
    const head=CSS.supports('color',split(parts[0],' ')[0])?'':parts.shift();
    const space=head.match(/\bin\s+([a-z0-9-]+(?:\s+\w+\s+hue)?)/i)?.[1]||'srgb';
    let coords,dist;
    if(radial) {
      const [px='50%',py='50%']=(head.split(/\bat\s+/)[1]||'').split(' ').filter(Boolean);
      const cx=length(px,w),cy=length(py,h);dist=Math.hypot(Math.max(cx,w-cx),Math.max(cy,h-cy));
      const radius=head.match(/([\d.]+)px/);if(radius)dist=num(radius[1]);coords=[x+cx,y+cy,dist];
    } else {
      const dir=head.match(/to (top|bottom|left|right)/)?.[1];
      const angle=(head.match(/(-?[\d.]+)deg/)?.[1]??({left:270,right:90,top:0,bottom:180}[dir]??180))*Math.PI/180;
      const dx=Math.sin(angle),dy=-Math.cos(angle);dist=Math.abs(w*dx)+Math.abs(h*dy);
      coords=[x+(w-dx*dist)/2,y+(h-dy*dist)/2,x+(w+dx*dist)/2,y+(h+dy*dist)/2];
    }
    const stops=parts.flatMap(v=>{const [c,...p]=split(v,' ');return CSS.supports('color',c)?(p.length?p:[null]).map(t=>[t===null?null:length(t,dist)/dist,c]):[];});
    if(stops.length<2)return null;
    stops[0][0]??=0;stops.at(-1)[0]??=1;
    for(let i=1;i<stops.length;i++) {
      if(stops[i][0]===null){let j=i;while(stops[j][0]===null)j++;stops[i][0]=stops[i-1][0]+(stops[j][0]-stops[i-1][0])/(j-i+1);}
      stops[i][0]=Math.max(stops[i-1][0],stops[i][0]);
    }
    const dense=[];
    for(let j=0;j<stops.length-1;j++) {
      const [a,c]=stops[j],[b,d]=stops[j+1],n=space==='srgb'?1:16;
      for(let k=0;k<n;k++)dense.push([a+(b-a)*k/n,color(k?`color-mix(in ${space}, ${c}, ${d} ${100*k/n}%)`:c)]);
    }
    dense.push([stops.at(-1)[0],color(stops.at(-1)[1])]);return {coords,stops:dense};
  }
  function lines(node,s) {
    const range=doc.createRange(), out=[], vertical=s.writingMode.startsWith('vertical');
    const size=num(s.fontSize); if(!size)return [];
    ctx.font=`${s.fontStyle} ${s.fontWeight} ${s.fontSize} ${s.fontFamily}`;
    const met=ctx.measureText('Mg'), ascent=met.fontBoundingBoxAscent,descent=met.fontBoundingBoxDescent;
    const axes=[...s.fontVariationSettings.matchAll(/["'](.{4})["']\s+([+-]?[\d.]+)/g)].map(m=>[m[1],+m[2]]);
    const style={family:s.fontFamily,weight:num(s.fontWeight),size,italic:s.fontStyle!=='normal',axes,color:color(s.color),align:s.textAlign,writing:s.writingMode,decoration:s.textDecorationLine,shadows:shadow(s.textShadow)};
    let i=0,last;
    for(let c of node.data) {
      range.setStart(node,i); i+=c.length; range.setEnd(node,i);
      const r=range.getBoundingClientRect();if(!r.width||!r.height) continue;
      if(/\s/.test(c)&&!s.whiteSpace.startsWith('pre')) c=' ';
      if(s.textTransform==='uppercase')c=c.toUpperCase();if(s.textTransform==='lowercase')c=c.toLowerCase();
      const x=r.left+scrollX,y=r.top+scrollY,base=y+(r.height-ascent-descent)/2+ascent;
      if(!last||vertical||Math.abs(last.baseline-base)>.4){
        last={kind:'text',rect:[x,y,r.width,r.height],baseline:base,text:'',advances:[],...style};out.push(last);
      }
      last.text+=c;last.rect[2]=x+r.width-last.rect[0];
      for(const ch of c)last.advances.push(r.width/Array.from(c).length);
    }
    return out;
  }
  function inlineSvg(el,box) {
    const copy=el.cloneNode(true), src=[el,...el.querySelectorAll('*')], dst=[copy,...copy.querySelectorAll('*')];
    src.forEach((n,i)=>{
      const s=css(n);for(const key of ['color','fill','stroke','stroke-width','stroke-dasharray','stroke-linecap','stroke-linejoin','fill-rule','fill-opacity','stroke-opacity','stop-color','stop-opacity','font-family','font-size','font-weight','opacity']) {
        const v=s.getPropertyValue(key);if(v)dst[i].style.setProperty(key,v.replace(/url\("[^"#]*#/g,'url("#'));
      }
    });
    copy.style.opacity='1';copy.setAttribute('width',box[2]);copy.setAttribute('height',box[3]);
    return {kind:'svg',rect:box,markup:new XMLSerializer().serializeToString(copy)};
  }
  function polygonClip(value, box) {
    if (!value || value === 'none') return null;
    const m = /^polygon\((.*)\)$/.exec(value.trim());
    if (!m) return null;
    const [x, y, w, h] = box, pts = [];
    for (const raw of split(m[1])) {
      const parts = raw.trim().split(/\s+/).filter(Boolean);
      if (parts.length < 2) return null;
      pts.push([x + length(parts[0], w), y + length(parts[1], h)]);
    }
    return pts.length >= 3 ? pts : null;
  }
  function order(el,parent) {
    if(el.nodeType===3)return [4,0,0];
    const s=css(el),flex=/flex|grid/.test(parent.display), z=s.zIndex==='auto'||(!flex&&s.position==='static')?0:num(s.zIndex);
    const stack=matrices.has(el)||s.position!=='static'||s.opacity<1||s.isolation==='isolate'||s.filter!=='none'||s.mixBlendMode!=='normal'||s.clipPath!=='none'||(flex&&s.zIndex!=='auto');
    return [z<0?1:z>0?6:stack?5:s.cssFloat!=='none'?3:s.display.startsWith('inline')?4:2,z,flex?num(s.order):0];
  }
  async function walk(el) {
    const s=css(el),tag=el.localName;
    if(/^(head|script|style|link|meta|template|noscript)$/.test(tag)||s.display==='none'||s.visibility==='hidden'||s.opacity==='0') return [];
    const box=rect(el),[x,y,w,h]=box, r=radii(s,w,h), front=[],top=tag==='html'||tag==='body';
    let children=[];
    const matrix=matrices.get(el);let transform=null;
    if(matrix){const {matrix:m,ox,oy}=matrix,t=new DOMMatrix().translate(x+ox,y+oy).multiply(m).translate(-x-ox,-y-oy);transform=[t.a,t.b,t.c,t.d,t.e,t.f];}
    const sides=['Top','Right','Bottom','Left'].map(k=>[num(s['border'+k+'Width']),s['border'+k+'Style'],color(s['border'+k+'Color'])]);
    const fill=color(s.backgroundColor),shadowList=shadow(s.boxShadow);
    const hasBox=fill[3]||s.backgroundImage!=='none'||sides.some(a=>a[0])||shadowList.length;
    const layer=el.dataset.layer||null, name=el.dataset.name||el.dataset.group||el.id||[...el.classList].find(c=>/card|badge|hero|title|foot|header|icon/.test(c))||tag+'-'+(el.textContent||'').trim().slice(0,8);
    const clipText = s.backgroundClip==='text' || s.webkitBackgroundClip==='text' || s.getPropertyValue('-webkit-background-clip')==='text';
    const maskActive = s.maskImage!=='none' || (s.webkitMaskImage && s.webkitMaskImage!=='none');
    const rawClip = s.clipPath && s.clipPath!=='none' ? s.clipPath : '';
    const polygon = rawClip ? polygonClip(rawClip, box) : null;
    const complex=s.filter!=='none'||maskActive||s.backdropFilter!=='none'||tag==='canvas'||(tag==='svg'&&el.querySelector('filter'))||clipText||(!!rawClip&&!polygon);
    if(complex&&w&&h&&!top){
      const pad=Math.ceil(num(s.filter.match(/blur\(([\d.]+)/)?.[1])*3);
      const clip=[Math.max(0,Math.floor(x-pad)),Math.max(0,Math.floor(y-pad)),Math.ceil(w+2*pad),Math.ceil(h+2*pad)];
      const index=isolated.push(clip)-1;targets.push(el);
      const reasons=[];
      if(clipText)reasons.push('background-clip:text 渐变文字');
      if(s.filter!=='none')reasons.push('filter');
      if(maskActive)reasons.push('mask-image');
      if(s.backdropFilter!=='none')reasons.push('backdrop-filter');
      if(tag==='canvas')reasons.push('canvas');
      if(tag==='svg'&&el.querySelector('filter'))reasons.push('svg-filter');
      if(rawClip&&!polygon)reasons.push('clip-path:'+rawClip.slice(0,32));
      warnings.push(`${clipText?'渐变文字「':'元素「'}${name}」(${Math.round(x)},${Math.round(y)},${Math.round(w)}x${Math.round(h)})已隔离栅格化(原因:${reasons.join('+')};外观保真,不可编辑)`);
      if(s.backdropFilter!=='none')warnings.push('隔离背景滤镜时不包含背后图层');
      children.push({kind:'raster',rect:clip,index});
    } else if(tag==='svg')children.push(inlineSvg(el,box));
    else {
      if(w&&h&&hasBox) {
        let bg=box;
        if(top && (tag==='html'||!color(css(doc.documentElement).backgroundColor)[3]))bg=[0,0,Math.max(innerWidth,w),Math.max(innerHeight,doc.documentElement.scrollHeight)];
        for(const sh of shadowList) {
          const p=sh.spread;
          if(w+2*p>0&&h+2*p>0)children.push({kind:'box',rect:[x+sh.dx-p,y+sh.dy-p,w+p*2,h+p*2],
            radii:r.map(pair=>pair.map(a=>a?Math.max(0,a+p):0)),color:sh.color,blur:sh.blur,exclude:{rect:box,radii:r}});
        }
        if(fill[3])children.push({kind:'box',rect:bg,radii:r,color:fill});
        const layers=split(s.backgroundImage),sizes=split(s.backgroundSize),positions=split(s.backgroundPosition);
        for(let i=layers.length-1;i>=0;i--){
          const v=layers[i];if(v==='none')continue;
          if(v.startsWith('url('))children.push(await image(urlOf(v),bg,sizes[i%sizes.length],positions[i%positions.length],r));
          else if(/^(radial|linear)-gradient/.test(v)) {
            const g=gradient(v,bg);if(g)children.push({kind:'gradient',rect:bg,radii:r,...g});else warnings.push('渐变色标无法解析');
          }else warnings.push('未支持的背景层：'+v.slice(0,22));
        }
        if(sides.some(a=>a[0]))children.push({kind:'border',rect:box,radii:r,sides});
      }
      if(tag==='img'&&w&&h&&el.naturalWidth) {
        const l=sides[3][0]+num(s.paddingLeft),t=sides[0][0]+num(s.paddingTop);
        front.push(await image(el.currentSrc||el.src,[x+l,y+t,w-l-sides[1][0]-num(s.paddingRight),h-t-sides[2][0]-num(s.paddingBottom)],s.objectFit,s.objectPosition,r));
      }
      const nodes=[...el.childNodes].filter(n=>n.nodeType===1||n.nodeType===3).map(n=>[n,...order(n,s)]);
      nodes.sort((a,b)=>a[1]-b[1]||a[2]-b[2]||a[3]-b[3]);
      for(const [n] of nodes)front.push(...(n.nodeType===3?lines(n,s):await walk(n)));
      if(front.length && !top && (s.overflowX!=='visible'||s.overflowY!=='visible')) {
        const [t,bottom]=[sides[0][0],sides[2][0]],l=sides[3][0],right=sides[1][0];
        const clip={rect:[x+l,y+t,w-l-right,h-t-bottom],radii:r.map(([a,b],i)=>[Math.max(0,a-([0,3].includes(i)?l:right)),Math.max(0,b-(i<2?t:bottom))])};
        children.push({kind:'group',name:'',opacity:1,blend:'normal',clip,children:front});
      } else children.push(...front);
      if(polygon)children=[{kind:'group',name:'',layer:null,opacity:1,blend:'normal',polygon,children}];
    }
    if(!children.length)return [];
    const semantic=!!(el.hasAttribute('data-group')||el.dataset.name||layer||tag==='svg'||complex||(!top&&((hasBox&&front.length)||(/^(section|article|header|footer|main|figure)$/.test(tag)&&children.length>=2))));
    if(!semantic&&!transform&&s.opacity==='1'&&s.mixBlendMode==='normal')return children;
    return [{kind:'group',name,layer,transform,opacity:complex?1:+s.opacity,blend:s.mixBlendMode,children}];
  }
  const root=await walk(doc.documentElement);
  let undo=[];
  window.__kilnIsolate=async index=>{
    for(const [e,st] of undo)st===null?e.removeAttribute('style'):e.setAttribute('style',st);undo=[];
    if(index<0)return;
    const target=targets[index];
    for(const e of doc.querySelectorAll('*')) {
      if(e===target||target.contains(e))continue;
      undo.push([e,e.getAttribute('style')]);
      e.style.setProperty('visibility','hidden','important');
      if(e.contains(target)){e.style.setProperty('opacity','1','important');e.style.setProperty('background','none','important');}
    }
    undo.push([target,target.getAttribute('style')]);target.style.setProperty('visibility','visible','important');
    await new Promise(r=>requestAnimationFrame(()=>requestAnimationFrame(r)));
  };
  return {root,assets,faces,isolated,warnings,title:doc.title,height:doc.documentElement.scrollHeight};
})()
