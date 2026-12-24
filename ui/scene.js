const NAME = 'quasar', F_DISP = 'Candara, "Segoe UI", sans-serif', F_UI = '"Nirmala UI", "Segoe UI", sans-serif', F_CAP = '"Leelawadee UI", "Nirmala UI", sans-serif';
/* glass "photo": a frosted, see-through card with a rim light and a hint of dispersion */
function rr(x, y, w, h, r) { ctx.beginPath(); ctx.roundRect(x, y, w, h, r); }
function glass(i, x, y, s, rot = 0, a = 1, sx = 1, sy = 1) {
  if (s < 3 || a <= 0) return;
  const w = s, h = s*.76, r = Math.min(10, s*.15);
  ctx.save(); ctx.globalAlpha = a; ctx.translate(x, y); ctx.rotate(rot); ctx.scale(sx, sy);
  rr(-w/2, -h/2, w, h, r); const body = ctx.createLinearGradient(-w/2, -h/2, w/2, h/2); body.addColorStop(0, '#ffffff30'); body.addColorStop(.5, '#ffffff0d'); body.addColorStop(1, '#ffffff1c'); ctx.fillStyle = body; ctx.fill();
  const pic = PHOTOS[i % PHOTOS.length], k = pic.width / 96;
  ctx.save(); rr(-w/2 + 3, -h/2 + 3, w - 6, h - 6, Math.max(2, r - 3)); ctx.clip(); ctx.globalAlpha = a*(pic.real ? .8 : .7); ctx.drawImage(pic, 5*k, 5*k, 86*k, 58*k, -w/2 + 3, -h/2 + 3, w - 6, h - 6);
  ctx.globalAlpha = pic.real ? a*.45 : a; const sh = ctx.createLinearGradient(-w/2, -h/2, w*.15, h*.15); sh.addColorStop(0, '#ffffff66'); sh.addColorStop(.45, '#ffffff10'); sh.addColorStop(.46, '#fff0'); ctx.fillStyle = sh; ctx.fillRect(-w/2, -h/2, w, h); ctx.restore();
  ctx.lineWidth = 1.3; rr(-w/2, -h/2, w, h, r); const rim = ctx.createLinearGradient(-w/2, -h/2, w/2, h/2); rim.addColorStop(0, '#ffffffee'); rim.addColorStop(.35, '#ffffff40'); rim.addColorStop(.7, '#ffffff22'); rim.addColorStop(1, '#ffffff99'); ctx.strokeStyle = rim; ctx.stroke();
  ctx.globalCompositeOperation = 'lighter'; ctx.lineWidth = 1; ctx.globalAlpha = a*.35;
  ctx.save(); ctx.translate(-.9, 0); rr(-w/2, -h/2, w, h, r); ctx.strokeStyle = '#4de3ff'; ctx.stroke(); ctx.restore();
  ctx.save(); ctx.translate(.9, 0); rr(-w/2, -h/2, w, h, r); ctx.strokeStyle = '#ff4de0'; ctx.stroke(); ctx.restore();
  ctx.restore();
}
function ttext(s, x, y, size, color, kind = 'ui', align = 'center', spacing = 0) {
  ctx.font = `300 ${size}px ${kind === 'disp' ? F_DISP : kind === 'cap' ? F_CAP : F_UI}`; ctx.letterSpacing = spacing + 'px'; ctx.fillStyle = color; ctx.textAlign = align; ctx.textBaseline = 'middle';
  ctx.filter = size >= 60 ? 'url(#rm)' : 'none'; ctx.fillText(s, x + (align === 'center' ? spacing/2 : 0), y); ctx.filter = 'none'; ctx.letterSpacing = '0px';
}

/* The big number is a dial: only the digits that change roll down into place, stretched by motion blur, with a small bounce.
   They speed up from rest, fade as they leave or arrive, and pass through soft edges, so no line shows. */
const roll = { from: '', to: '', unit: 'GB', oldUnit: 'GB', at: -1e9, ms: 260, step: 35, dist: 84, width: 0 };
const NUM_FONT = `300 92px ${F_DISP}`;
const bounce = k => { const s = 2.2; k = clamp(k); k = k*k*(3 - 2*k) - 1; return 1 + k*k*((s + 1)*k + s); };
/* the rolling digits are drawn apart, on a strip from y = 24 to 148, to fade its top and bottom */
const strip = document.createElement('canvas'), sg = strip.getContext('2d');
strip.width = W*2; strip.height = 124*2; sg.setTransform(2, 0, 0, 2, 0, -48);
const edges = sg.createLinearGradient(0, 30, 0, 142);
[[0, 0], [22/112, 1], [98/112, 1], [1, 0]].forEach(([at, a]) => edges.addColorStop(at, `rgba(0,0,0,${a})`));
/* digits keyed by their place around the decimal point, so 99.98 to 100.0 lines up */
const places = t => { const dot = t.indexOf('.') < 0 ? t.length : t.indexOf('.'), o = {}; [...t].forEach((c, i) => o[dot - i] = c); return o; };
const rolling = now => now - roll.at < roll.ms + roll.step*Math.max(roll.from.length, roll.to.length);
function bigNumber(now) {
  // a falling number changes every frame: take a new value only about three times a second, so each roll can finish
  if ((view.num !== roll.to || view.unit !== roll.unit) && (calm || !rolling(now) && now - roll.at >= 330))
    Object.assign(roll, { from: roll.to, to: view.num, oldUnit: roll.unit, unit: view.unit, at: calm ? -1e9 : now });
  ctx.font = NUM_FONT; ctx.letterSpacing = '0px';
  const wide = c => c === undefined ? 0 : ctx.measureText(c).width + 4;
  if (!rolling(now)) { roll.width = [...roll.to].reduce((n, c) => n + wide(c), 0); ttext(roll.to, 450, 92, 92, '#fff6ee', 'disp', 'center', 4); return; }
  const A = places(roll.from), B = places(roll.to), keys = Object.keys({ ...A, ...B }).map(Number).sort((a, b) => b - a);
  const grow = easeOut(clamp((now - roll.at)/roll.ms)), widths = keys.map(k => lerp(wide(A[k]), wide(B[k]), grow));
  roll.width = widths.reduce((a, b) => a + b, 0);
  let x = 452 - roll.width/2, turn = 0;
  sg.globalCompositeOperation = 'source-over'; sg.globalAlpha = 1; sg.clearRect(0, 24, W, 124);
  sg.font = NUM_FONT; sg.fillStyle = '#fff6ee'; sg.textAlign = 'center'; sg.textBaseline = 'middle';
  ctx.save(); ctx.font = NUM_FONT; ctx.fillStyle = '#fff6ee'; ctx.textAlign = 'center'; ctx.textBaseline = 'middle';
  keys.forEach((key, i) => {
    const cx = x + widths[i]/2 - 2, old = A[key], next = B[key]; x += widths[i];
    const k = old === next ? 1 : clamp((now - roll.at - roll.step*turn++)/roll.ms);
    if (k === 1) { if (next !== undefined) { ctx.filter = 'url(#rm)'; ctx.fillText(next, cx, 92); ctx.filter = 'none'; } return; }
    const y = bounce(k), blur = Math.abs(bounce(k + .04) - bounce(k - .04))*roll.dist*2.2, copies = blur < 1 ? 1 : Math.max(14, Math.ceil(blur));   // about a pixel apart, so no stripes show
    for (const [c, at] of [[next, y - 1], [old, y]]) if (c !== undefined) {
      sg.globalAlpha = (copies === 1 ? 1 : 2.2/copies)*clamp(1 - Math.abs(at));
      for (let j = 0; j < copies; j++) sg.fillText(c, cx, 92 + at*roll.dist + (copies === 1 ? 0 : blur*(j/(copies - 1) - .5)));
    }
  });
  sg.globalCompositeOperation = 'destination-in'; sg.globalAlpha = 1; sg.fillStyle = edges; sg.fillRect(0, 24, W, 124);
  ctx.drawImage(strip, 0, 24, W, 124);
  ctx.restore();
}
/* a short left-right shake, to catch the eye when a message that matters appears */
function shake(now) {
  const k = (now - view.shakeAt)/420, path = [0, -1, 1, -.7, .7, -.4, .2, 0];
  if (calm || !(k >= 0 && k < 1)) return 0;
  const at = easeOut(k)*(path.length - 1), i = Math.floor(at);
  return lerp(path[i], path[i + 1], at - i)*12;
}

/* The orbiting photos. Each leaves a streak as long as the path it covered in the last moment, so the length follows its real speed. */
const orbit = { t: 0, p: 0, at: 0, spin: 0, gear: 1, vt: 0, vp: 0 };
function place(i, t, q, cx, cy) {
  const suck = state === 'idle' ? 0 : clamp(q*1.9 - rnd(i+7)*.9);
  const home = 190 + rnd(i)*260, d = lerp(home, 45, suck*suck);
  const a = rnd(i+1)*TAU + t*(.05 + 14/home*.6) + suck*suck*7;
  const x = cx + Math.cos(a)*d*1.35, y = cy + Math.sin(a)*d*.62 - Math.cos(a)*d*.16;
  const s = (30 + rnd(i+2)*34)*(1 - suck*.7), rot = suck ? Math.atan2(cy - y, cx - x) : Math.sin(t*.5 + i)*.4;
  const near = ((x - 485)/215)**2 + ((y - 105)/75)**2;   // thin out in front of the numbers so they stay readable
  return { x, y, s, rot, suck, a: suck > .93 ? 0 : clamp(near*near, .12) };
}
function photos(t) {
  const now = performance.now(), dt = clamp((now - orbit.at)/1000, .001, .1), ease = 1 - Math.exp(-dt*6);
  // a real run creeps along for minutes, so the photos circle faster while it works
  orbit.gear += ((state === 'working' ? 6 : 1) - orbit.gear)*(1 - Math.exp(-dt*1.5));
  const step = (t - orbit.t)*orbit.gear;
  orbit.spin += step;
  orbit.vt += (clamp(step/dt, 0, 6) - orbit.vt)*ease;
  orbit.vp += ((state === 'idle' ? 0 : clamp((p - orbit.p)/dt, 0, .3)) - orbit.vp)*ease;
  Object.assign(orbit, { t, p, at: now });
  const cx = 450 + (sx - 450)*.05, cy = 275 + (sy - 300)*.05;
  for (let i = 0; i < 40; i++) {
    const c = place(i, orbit.spin, p, cx, cy);
    const past = k => place(i, orbit.spin - orbit.vt*k, p - orbit.vp*k, cx, cy);
    const span = calm ? 0 : .4*(1 - c.suck*.75), end = past(span), len = Math.hypot(c.x - end.x, c.y - end.y);
    const n = len < 2 || c.s < 3 ? 0 : Math.min(40, Math.ceil(len/2));
    for (let j = n; j > 0; j--) {   // the streak: just the picture, fainter the further back
      const g = past(span*j/n), pic = PHOTOS[i % PHOTOS.length], k = pic.width/96, w = g.s, h = g.s*.76;
      if (g.a <= 0 || g.s < 7) continue;
      ctx.save(); ctx.globalAlpha = g.a*(1 - j/n)*Math.min(.45, 2.6/n); ctx.translate(g.x, g.y); ctx.rotate(g.rot); ctx.scale(1 + g.suck*.9, 1 - g.suck*.3);
      ctx.drawImage(pic, 5*k, 5*k, 86*k, 58*k, -w/2 + 3, -h/2 + 3, w - 6, h - 6); ctx.restore();
    }
    glass(i, c.x, c.y, c.s, c.rot, c.a, 1 + c.suck*.9, 1 - c.suck*.3);
  }
}

D.hole = { name: 'Event Horizon', ac: '#ff8a4d', dur: 5200,
  frag: `
float pn(vec2 q,float per){vec2 i=floor(q),f=fract(q);f=f*f*(3.-2.*f);float y0=mod(i.y,per),y1=mod(i.y+1.,per);
  return mix(mix(h(vec2(i.x,y0)),h(vec2(i.x+1.,y0)),f.x),mix(h(vec2(i.x,y1)),h(vec2(i.x+1.,y1)),f.x),f.y);}
void main(){
  vec2 f=P(); vec2 C=vec2(450.,345.)+vec2(m.x-450.,300.-m.y)*.05;
  vec2 u=(f-C)/620.; float r=length(u);
  float R=mix(.125,.062,p);
  float k1=R*R*1.9/max(r*r,.0009);
  vec2 bent=u*(1.-k1);
  float c=cos(t*.012),sn=sin(t*.012); bent=mat2(c,-sn,sn,c)*bent;
  vec3 col=vec3(.008,.01,.024)+vec3(.10,.035,.16)*pow(n(bent*3.+t*.02)*n(bent*7.+3.),1.5);
  for(float k=1.;k<4.;k++){
    for(int ch=0;ch<3;ch++){
      float sc=1.+(float(ch)-1.)*.012*(1.+k1*3.);
      vec2 g=bent*sc*40.*k,id=floor(g); float st=h(id+k);
      float v=step(.955,st)*smoothstep(.2,0.,length(fract(g)-.5))*(.5+.5*sin(t*2.+st*90.))/k*1.5;
      if(ch==0)col.r+=v; else if(ch==1)col.g+=v; else col.b+=v;
    }
  }
  vec2 d=vec2(u.x,u.y*3.6+u.x*.55); float dr=length(d)/R, ang=atan(d.y,d.x);
  float an=ang/6.28318;
  float swirl=pn(vec2(dr*9.,an*19.-t*(1.6+p*5.)+dr*5.),19.)*.7+pn(vec2(dr*28.,an*57.-t*3.),57.)*.5;
  float disk=smoothstep(1.15,1.5,dr)*smoothstep(3.9,1.7,dr)*swirl;
  float dop=smoothstep(.25,-.25,u.x);
  vec3 hot=mix(vec3(1.,.28,.12),vec3(1.,.86,.6),smoothstep(2.6,1.3,dr));
  hot=mix(hot,vec3(.7,.88,1.),dop*.4*smoothstep(2.2,1.2,dr));
  hot*=1.+.9*dop;
  float front=step(u.y*3.6+u.x*.55,0.);
  float arch=exp(-pow((r-R*1.4)/(R*.2),2.))*(.45+.55*pn(vec2(r*34.,atan(u.y,u.x)/6.28318*38.-t*(2.+p*4.)),38.))*(.55+.7*smoothstep(-.02,.1,u.y));
  float photon=exp(-pow((r-R*1.06)/(R*.025),2.))*(1.4+p*2.);
  col+=hot*arch*1.5+hot*disk*1.5*(1.-front);
  col*=smoothstep(R*.98,R*1.04,r);
  col+=hot*disk*1.7*front;
  col+=vec3(1.,.8,.6)*photon*.8*smoothstep(R*.9,R,r);
  col+=vec3(1.,.4,.2)*R*R*.9/(r*r+.04)*.25*(1.+p);
  float jet=exp(-pow(u.x/(.006+abs(u.y)*.05),2.))*exp(-abs(u.y)*2.6)*smoothstep(R*.8,R*1.5,abs(u.y))*(.4+.6*n(vec2(u.y*30.-t*14.,3.)));
  col+=vec3(.55,.75,1.)*jet*clamp(p*(1.-p)*4.2,0.,1.)*1.2;
  float sr=abs(r-w*.75); col+=vec3(1.,.6,.3)*exp(-sr*sr*1100.)*exp(-w*1.6)*step(.5,s)*(1.-smoothstep(R*1.2,R*1.04,r));
  /* the interface is bent by the same gravity: text and glass photos stretch and curl around the hole, and relax when W falls to 0 */
  float kU=min(W*.3*R*R*1.9/max(r*r,.0009),.9);
  float aU=W*kU*.7; float cu=cos(aU),su=sin(aU);
  vec2 sp=C+mat2(cu,-su,su,cu)*u*(1.-kU)*620.;
  vec4 ui=texture2D(U,sp/vec2(900.,620.));
  ui*=smoothstep(R*.92,R*1.12,r);
  col=col*(1.-ui.a)+ui.rgb;
  gl_FragColor=vec4(col,1.);
}`,
  draw(t) {
    const cx = 450 + (sx - 450)*.05, cy = 275 + (sy - 300)*.05, lit = state === 'idle' || state === 'working' ? 1 : 0;
    photos(t);
    ttext(NAME, 30, 38, 24, '#f6efe8e6', 'disp', 'left', 8);
    const now = performance.now();
    bigNumber(now);
    if (view.was && state !== 'idle') {   // the original size, faint, beside the falling number
      const x = 450 + roll.width / 2 + 20;
      ttext('was', x, 82, 12, '#f6efe866', 'cap', 'left', 3); ttext(view.was, x, 102, 17, '#f6efe877', 'ui', 'left', 1);
    }
    ttext((now - roll.at < roll.ms/2 ? roll.oldUnit : roll.unit) + (state === 'done' ? '  ·  ' + view.tag : '  ·  OF PHOTOS'), 450, 146, 13, '#f6efe8bb', 'cap', 'center', 5);
    if (state === 'done' && view.less) ttext(view.less, 450, 170, 12, '#ffb976', 'cap', 'center', 3);
    if (state === 'idle') { ttext('Click the black hole', 450, 494, 24, '#fff6eeff', 'ui', 'center', 2.5); ttext(view.idleSub, 450 + shake(now), 522, 13.5, '#f6efe888', 'cap', 'center', 1.5); }
    else if (state === 'working') { ttext(view.workHint, 450, 494, 20, '#fff6eecc', 'ui', 'center', 2); ttext(view.workSub, 450, 520, 13.5, '#f6efe888', 'cap', 'center', 1.5); }
  } };
