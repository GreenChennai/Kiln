// 仅对受时钟控制、布局相互独立的场景拆分缓存。未识别的依赖让整次缓存失效。
(async requests => {
  const ab = window.__ab;
  if (!ab?.getShots || !ab.frameSignature || document.querySelector('object,embed,svg animate,svg set') ||
      [...document.querySelectorAll('*')].some(e => e.shadowRoot)) return null;
  const shots = ab.getShots();
  if (!shots.length || shots.length > 512 || shots[0].start !== 0) return null;
  const clone = document.documentElement.cloneNode(true), elements = [...document.querySelectorAll('*')];
  const copies = [clone,...clone.querySelectorAll('*')], seen = new Set(), parts = [];
  for (const s of shots) {
    const nodes = document.querySelectorAll(s.sel), el = nodes[0];
    if (nodes.length !== 1 || seen.has(el) || !Number.isFinite(s.start) || !(s.end > s.start) || !s.independent) return null;
    seen.add(el);
    const style = getComputedStyle(el), copy = copies[elements.indexOf(el)];
    if (el.parentElement !== document.body || style.position !== 'absolute' || el.querySelector('script,style,link') ||
        el.style.opacity !== style.opacity && +el.style.opacity !== +style.opacity) return null;
    parts.push({start:s.start, until:s.hiddenAt, html:copy.outerHTML, spec:s.fingerprint});
    // 保留元素及其属性、场景顺序；仅省去独立镜头内的文字。
    const it = document.createTreeWalker(copy,NodeFilter.SHOW_TEXT);
    while (it.nextNode()) if (it.currentNode.data.trim()) it.currentNode.data='@';
  }
  // 仅拆分完整的 JSON 声明。其他脚本、外部依赖、时间边界、选择器均进入全局键。
  // 只有完全局限在本镜头子树内的缓动才允许局部失效，避免跨镜头选择器误命中。
  for (const script of clone.querySelectorAll('script:not([src])')) {
    const match = /^\s*(?:window\.)?__ab\.timeline\s*\(\s*(\{[\s\S]*\})\s*\)\s*;?\s*$/.exec(script.textContent);
    if (!match) continue;
    let spec;
    try { spec = JSON.parse(match[1]); } catch { continue; }
    if (spec.scenes?.length !== shots.length || spec.scenes.some((s,i)=>JSON.stringify(s)!==shots[i].fingerprint)) continue;
    for (const s of spec.scenes) {
      const root = document.querySelector(s.sel);
      for (const item of s.items || []) {
        if (typeof item.sel !== 'string') continue;
        const nodes = [...document.querySelectorAll(item.sel)];
        if (!nodes.length || !nodes.every(n=>n!==root && root.contains(n))) continue;
        delete item.ease;
        if (item.out) delete item.out.ease;
      }
    }
    script.textContent = JSON.stringify(spec);
  }
  const resources = [], entries = new Set([...requests,...performance.getEntriesByType('resource').map(e=>e.name)]);
  if (entries.size>1024) return null;
  for (const name of [...entries].sort()) {
    const url = new URL(name);
    if (url.protocol==='data:') continue;
    if (url.origin!==location.origin || url.protocol!=='http:') return null;
    const r = await fetch(url,{cache:'no-store'});
    if (!r.ok || +(r.headers.get('Content-Length')||0)>67108864) return null;
    const data = await r.arrayBuffer();
    if (data.byteLength > 67108864) return null;
    resources.push([url.pathname+url.search,Array.from(new Uint8Array(await crypto.subtle.digest('SHA-256',data)))]);
  }
  return {parts,global:[clone.outerHTML,resources,location.pathname,navigator.userAgent,devicePixelRatio]};
})
