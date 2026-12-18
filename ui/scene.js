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
    for (let i = 0; i < 40; i++) {
      const suck = state === 'idle' ? 0 : clamp(p*1.9 - rnd(i+7)*.9);
      const home = 190 + rnd(i)*260, d = lerp(home, 45, suck*suck);
      const a = rnd(i+1)*TAU + t*(.05 + 14/home*.6) + suck*suck*7;
      const x = cx + Math.cos(a)*d*1.35, y = cy + Math.sin(a)*d*.62 - Math.cos(a)*d*.16;
      const dir = Math.atan2(cy - y, cx - x), s = (30 + rnd(i+2)*34)*(1 - suck*.7);
      const near = ((x - 485)/215)**2 + ((y - 105)/75)**2;   // thin out in front of the numbers so they stay readable
      glass(i, x, y, s, suck ? dir : Math.sin(t*.5 + i)*.4, suck > .93 ? 0 : clamp(near*near, .12), 1 + suck*.9, 1 - suck*.3);
    }
    ttext(NAME, 30, 38, 24, '#f6efe8e6', 'disp', 'left', 8);
    ttext(gb(), 450, 92, 92, '#fff6ee', 'disp', 'center', 4);
    if (view.was && state !== 'idle') {   // the original size, faint, beside the falling number
      ctx.font = `300 92px ${F_DISP}`; ctx.letterSpacing = '4px'; const x = 450 + ctx.measureText(gb()).width / 2 + 20; ctx.letterSpacing = '0px';
      ttext('was', x, 82, 12, '#f6efe866', 'cap', 'left', 3); ttext(view.was, x, 102, 17, '#f6efe877', 'ui', 'left', 1);
    }
    ttext(view.unit + (state === 'done' ? '  ·  ' + view.tag : '  ·  OF PHOTOS'), 450, 146, 13, '#f6efe8bb', 'cap', 'center', 5);
    if (state === 'idle') { ttext('Click the black hole', 450, 494, 24, '#fff6eeff', 'ui', 'center', 2.5); ttext(view.idleSub, 450, 522, 13.5, '#f6efe888', 'cap', 'center', 1.5); }
    else if (state === 'working') { ttext('Click the black hole to pause', 450, 494, 20, '#fff6eecc', 'ui', 'center', 2); ttext(view.workSub, 450, 520, 13.5, '#f6efe888', 'cap', 'center', 1.5); }
  } };
