const W = 900, H = 620, GS = 2, $ = s => document.querySelector(s);
const c2 = $('#c2'), ctx = c2.getContext('2d'), glc = $('#gl'), gl = glc.getContext('webgl');
glc.width = W*GS; glc.height = H*GS;
const calm = matchMedia('(prefers-reduced-motion: reduce)').matches;
let cur = 'hole', state = 'idle', p = 0, t0 = 0, tw = 0, mx = 450, my = 300, sx = 450, sy = 300, E = 0;
const PI = Math.PI, TAU = PI*2;
const lerp = (a, b, k) => a + (b - a) * k, clamp = (v, a = 0, b = 1) => Math.max(a, Math.min(b, v));
const ease = k => k < .5 ? 4*k*k*k : 1 - Math.pow(-2*k+2, 3)/2;
const easeOut = k => 1 - Math.pow(1 - k, 3), easeIn = k => k*k*k;
const seg = (v, a, b) => clamp((v - a)/(b - a));
const rnd = i => { const x = Math.sin(i*127.1 + 3.7) * 43758.5453; return x - Math.floor(x); };
/* what the canvas writes: the big number, its unit, and the two small lines under "Click the black hole" (all fed by main.js) */
const view = { num: '…', unit: 'GB', was: '', workHint: 'Click the black hole to pause', idleSub: 'Looks exactly the same afterwards', tag: 'SWALLOWED FOR GOOD', workSub: 'Saving originals, then compressing' };
const gb = () => view.num;

/* little procedural snapshots, so the things being squeezed look like photos */
const DRAWN = Array.from({ length: 12 }, (_, i) => {
  const c = document.createElement('canvas'); c.width = 96; c.height = 76; const g = c.getContext('2d');
  g.fillStyle = '#f4f1ea'; g.fillRect(0, 0, 96, 76);
  const hue = (i*67) % 360, sky = g.createLinearGradient(0, 5, 0, 60);
  sky.addColorStop(0, `hsl(${hue} 70% 45%)`); sky.addColorStop(1, `hsl(${hue+50} 90% 72%)`);
  g.fillStyle = sky; g.fillRect(5, 5, 86, 58);
  g.fillStyle = '#fff6c8'; g.beginPath(); g.arc(20 + rnd(i)*56, 20 + rnd(i+1)*14, 7 + rnd(i+2)*5, 0, 7); g.fill();
  [0, 1].forEach(n => { g.fillStyle = `hsl(${hue+170+n*25} 40% ${32 - n*14}%)`; g.beginPath(); g.moveTo(5, 63);
    for (let x = 5; x <= 91; x += 14) g.lineTo(x, 34 + n*12 + rnd(i*9 + x + n)*18); g.lineTo(91, 63); g.fill(); });
  return c;
});
/* what orbits the hole: the drawn snapshots until the chosen folder's own pictures arrive */
let PHOTOS = DRAWN, photoSet = 0;
function setPhotos(urls) {
  const mine = ++photoSet;
  if (!urls || !urls.length) { PHOTOS = DRAWN; return; }
  Promise.all(urls.map(u => new Promise(res => {
    const im = new Image();
    im.onload = () => { const c = document.createElement('canvas'); c.width = 192; c.height = 152; c.real = true; c.getContext('2d').drawImage(im, 10, 10, 172, 116); res(c); };
    im.onerror = () => res(null);
    im.src = u;
  }))).then(cards => { const ok = cards.filter(Boolean); if (mine === photoSet) PHOTOS = ok.length ? ok : DRAWN; });
}
function text(s, x, y, size, color, w = 800, align = 'center') {
  ctx.font = `${w} ${size}px Brico`; ctx.fillStyle = color; ctx.textAlign = align; ctx.textBaseline = 'middle'; ctx.fillText(s, x, y);
}
const circle = (x, y, r, c) => { ctx.fillStyle = c; ctx.beginPath(); ctx.arc(x, y, Math.max(0, r), 0, 7); ctx.fill(); };
/* four-point glint */
function glint(x, y, r, c = '#fff', a = 1) {
  if (r <= .3 || a <= 0) return; ctx.save(); ctx.globalAlpha = a; ctx.globalCompositeOperation = 'lighter'; ctx.fillStyle = c; ctx.translate(x, y);
  ctx.beginPath(); ctx.moveTo(0, -r); ctx.quadraticCurveTo(0, 0, r, 0); ctx.quadraticCurveTo(0, 0, 0, r); ctx.quadraticCurveTo(0, 0, -r, 0); ctx.quadraticCurveTo(0, 0, 0, -r); ctx.fill(); ctx.restore();
}

/* ---------- shaders: every scene may bring a fragment shader; P() is the pixel in 900x620 space, y up ---------- */
const HEAD = `precision highp float; uniform float t,p,w,s,S,W; uniform vec2 m; uniform sampler2D U;
vec2 P(){return gl_FragCoord.xy/S;}
float h(vec2 q){return fract(sin(dot(q,vec2(41.3,289.1)))*43758.5);}
float n(vec2 q){vec2 i=floor(q),f=fract(q);f=f*f*(3.-2.*f);return mix(mix(h(i),h(i+vec2(1,0)),f.x),mix(h(i+vec2(0,1)),h(i+1.),f.x),f.y);}
float fbm(vec2 q){float a=.5,v=0.;for(int i=0;i<5;i++){v+=a*n(q);q=q*2.03+vec2(11.7,3.1);a*=.5;}return v;}
`;
const PROG = {}, D = {};
function program(k) {
  if (k in PROG) return PROG[k]; PROG[k] = null;
  const src = D[k].frag; if (!gl || !src) return null;
  const pr = gl.createProgram(); let ok = true;
  [[gl.VERTEX_SHADER, 'attribute vec2 a;void main(){gl_Position=vec4(a,0,1);}'], [gl.FRAGMENT_SHADER, HEAD + src]].forEach(([type, s]) => {
    const sh = gl.createShader(type); gl.shaderSource(sh, s); gl.compileShader(sh);
    if (!gl.getShaderParameter(sh, gl.COMPILE_STATUS)) { console.error(k, gl.getShaderInfoLog(sh)); ok = false; }
    gl.attachShader(pr, sh);
  });
  gl.linkProgram(pr); return PROG[k] = ok ? pr : null;
}
if (gl) { gl.bindBuffer(gl.ARRAY_BUFFER, gl.createBuffer()); gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-1,-1, 3,-1, -1,3]), gl.STATIC_DRAW); }
function shade(k, t) {
  const pr = program(k); if (!pr) { gl.clearColor(0, 0, 0, 1); gl.clear(gl.COLOR_BUFFER_BIT); return; }
  gl.viewport(0, 0, glc.width, glc.height); gl.useProgram(pr);
  const a = gl.getAttribLocation(pr, 'a'); gl.enableVertexAttribArray(a); gl.vertexAttribPointer(a, 2, gl.FLOAT, false, 0, 0);
  const u = (n, ...v) => gl['uniform' + v.length + 'f'](gl.getUniformLocation(pr, n), ...v);
  gl.activeTexture(gl.TEXTURE0); gl.bindTexture(gl.TEXTURE_2D, TEX); gl.pixelStorei(gl.UNPACK_FLIP_Y_WEBGL, true); gl.pixelStorei(gl.UNPACK_PREMULTIPLY_ALPHA_WEBGL, true); gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, c2); gl.uniform1i(gl.getUniformLocation(pr, 'U'), 0); u('W', WP);
  u('t', t); u('p', E); u('w', tw); u('s', state === 'idle' ? 0 : state === 'working' ? 1 : 2); u('S', GS); u('m', sx, sy);
  gl.drawArrays(gl.TRIANGLES, 0, 3);
}
let WP = 1;
const TEX = gl.createTexture(); gl.bindTexture(gl.TEXTURE_2D, TEX);
[[gl.TEXTURE_MIN_FILTER, gl.LINEAR], [gl.TEXTURE_MAG_FILTER, gl.LINEAR], [gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE], [gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE]].forEach(([a, b]) => gl.texParameteri(gl.TEXTURE_2D, a, b));
