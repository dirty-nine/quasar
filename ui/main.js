/* ---------- quasar: the interface, driven by the engine ----------
   Everything the person sees is the approved horizon design. This file only decides WHEN engine calls happen
   (the existing clicks) and feeds REAL numbers into the same values the animation already keys off:
   pd (progress shown), E (eased), view.num/unit (the big counter). */
const els = { top: $('#top'), dock: $('#dock'), paused: $('#paused'), done: $('#done'), cmp: $('#cmp'), opts: $('#opts') };
const LS = { get: k => { try { return localStorage.getItem(k); } catch { return null; } }, set: (k, v) => { try { localStorage.setItem(k, v); } catch {} } };
const vis = (el, on) => el.classList.toggle('hide', !on);
let last = performance.now(), T = 0;

/* ---------- numbers ---------- */
const GIB = 1024 ** 3, MIB = 1024 ** 2;
function fmt(b) {
  b = Math.max(0, b);
  if (b < 1024) return { num: '0.0', unit: 'GB' };
  if (b >= GIB) return { num: (b / GIB).toFixed(2), unit: 'GB' };
  if (b >= MIB) return { num: (b / MIB).toFixed(b >= 100 * MIB ? 1 : 2), unit: 'MB' };   // fine enough to see it fall
  return { num: String(Math.round(b / 1024)), unit: 'KB' };
}
const fmtS = b => { const f = fmt(b); return `${f.num} ${f.unit}`; };
const plural = (n, one, many) => `${n} ${n === 1 ? one : many}`;

/* ---------- state ---------- */
const F = { folder: null, seq: 0, scan: null, scanning: null, before: 0, run: null, summary: null, busy: false, optOutOk: false, cancelling: null, finishing: false, undoPct: null, freeArmed: 0, resume: null };
let S = { images: true, videos: true, recursive: true, mode: 'Lossless', quick: false, min_gain_pct: 5, quality_threshold: null, backup: false, strip_metadata: false, video_codec_upgrade: false, include_raw: false, enabled_techniques: [], heic_drop_auxiliary: false }, pd = 0, pt = 0, shown = 0, shownTarget = 0, saveTimer = 0, scanTimer = 0;
const msg = t => { view.idleSub = t || (S.backup ? 'Looks exactly the same afterwards' : 'Keep your own copy of this folder first'); };
const errText = e => ({
  busy: 'quasar is busy for a moment. Try again.',
  bad_folder: "That folder can't be opened. Pick another one.",
  not_on_pc: 'Copy these to your PC first.',
  backup_failed: /space/i.test(e.message) ? 'Not enough free space for the safety copy. Nothing was changed.' : "Couldn't make the safety copy, so nothing was changed.",
  no_backup: "Couldn't make the safety copy, so nothing was changed.",
  undo_unavailable: "The safety copy isn't there any more, so nothing was restored.",
  restore_failed: "Couldn't restore the originals. Nothing was changed.",
  cancelled: 'Stopped. Nothing was changed.',
  not_resumable: 'That run can no longer be picked up. Start again.',
})[e.code] || 'Something went wrong. Nothing was changed.';

/* ---------- sounds: very short and quiet, made here so there are no audio files ---------- */
let ac = null, cued = 0;
function tone(f0, f1, len, vol, at = 0, attack = .008) {
  const t = ac.currentTime + at, o = ac.createOscillator(), g = ac.createGain();
  o.frequency.setValueAtTime(f0, t); o.frequency.exponentialRampToValueAtTime(f1, t + len);
  g.gain.setValueAtTime(.0001, t); g.gain.exponentialRampToValueAtTime(vol, t + attack); g.gain.exponentialRampToValueAtTime(.0001, t + len);
  o.connect(g); g.connect(ac.destination); o.start(t); o.stop(t + len + .02);
}
const SOUNDS = {
  start: () => { tone(196, 110, .6, .11, 0, .05); tone(294, 165, .5, .04, 0, .05); tone(98, 82, .7, .06, 0, .1); },
  done: () => { tone(131, 131, .7, .12, 0, .09); tone(133, 133, .7, .06, 0, .09); tone(262, 262, .55, .035, 0, .09); tone(523, 523, .14, .07); tone(784, 784, .22, .07, .08); },
  pause: () => tone(420, 300, .09, .08),
  resume: () => tone(300, 430, .09, .08),
  tick: () => tone(1100, 900, .03, .04),
  thunk: () => tone(700, 550, .035, .05),
  files: () => { tone(1000, 1100, .03, .04); tone(1350, 1450, .035, .04, .045); },
};
function sound(name) {
  if (LS.get('quasar.sounds') === '0') return;
  if (!['tick', 'thunk', 'files'].includes(name)) cued = performance.now();
  try { ac = ac || new AudioContext(); ac.resume(); SOUNDS[name](); } catch (e) {}   // a sound must never stop a run
}
// Every button and choice ticks, switches and sliders thunk, choosing files steps up, unless the press already made its own sound.
document.addEventListener('click', e => {
  const el = e.target.closest('button, input');
  if (!el || (el.type === 'checkbox' && !el.checked)) return;   // a switch sounds only when turned on
  const at = performance.now(), name = el.type === 'checkbox' || el.type === 'range' ? 'thunk' : el.matches('[data-pick], [data-choose]') ? 'files' : 'tick';
  setTimeout(() => { if (cued < at) sound(name); });
}, true);

/* ---------- screens ---------- */
function setState(s) {
  state = s; tw = 0; $('#win').dataset.state = s; view.workHint = 'Click the black hole to pause';
  vis(els.top, s === 'idle'); vis(els.dock, s === 'idle'); vis(els.paused, s === 'paused'); vis(els.done, s === 'done'); vis(els.cmp, false);
  if (s === 'idle') view.was = '';
  if (s !== 'idle') els.opts.classList.add('hide');
  c2.style.cursor = s === 'idle' || s === 'working' ? 'pointer' : 'default';
  c2.setAttribute('aria-label', s === 'idle' ? 'Start compressing' : s === 'working' ? 'Pause compression' : 'Compression paused');
}
const pct = () => { const r = F.run; return r && r.total ? Math.round(r.done / r.total * 100) : 0; };
// A running job stops at 0.65, so photos are still in orbit until it has really finished; the rest are swallowed then.
const mapP = (done, total) => (total ? 0.05 + 0.6 * Math.min(1, done / total) : 0.05);
function pausedCard(text) {
  const r = F.run || { done: 0, total: 0, saved: 0 };
  $('#ptxt').textContent = text || `${pct()}% done  ·  ${r.saved > 1024 ? fmtS(r.saved) + ' saved so far' : 'nothing saved yet'}`;
  $('#pbar').style.width = pct() + '%';
  const cancel = document.querySelector('[data-cancel]'); cancel.disabled = false; cancel.textContent = 'Cancel';
}
function idleView() {
  if (state !== 'idle') return;
  if (F.scanning || !F.scan) { view.num = F.scanning ? '…' : '0.0'; view.unit = 'GB'; return; }
  const f = fmt(eligible()); view.num = f.num; view.unit = f.unit;
}
function eligible() {
  if (!F.scan || !S) return 0;
  return F.scan.by_kind.reduce((n, k) => n + (k.kind === 'image' && S.images || k.kind === 'video' && S.videos && S.mode !== 'Lossless' ? k.bytes : 0), 0);
}

/* What the small line under "Click the black hole" says about this folder. */
function folderNote() {
  if (!F.scan) return '';
  const videos = S.videos && S.mode === 'Lossless' && F.scan.by_kind.some(k => k.kind === 'video' && k.bytes);
  if (!eligible()) return videos ? 'Videos can’t shrink in Perfect quality. Turn it off to include them.' : 'Nothing here to shrink. Pick another folder.';
  return videos ? 'Videos are left alone in Perfect quality' : '';
}

/* ---------- folder + scan ---------- */
const base = p => { const m = String(p).replace(/[\\/]+$/, '').split(/[\\/]/); return m[m.length - 1] || p; };
const showFolder = p => { const el = $('#folder'); el.textContent = base(p); el.title = p; };
// A folder, or hand-picked files (`picks`): the engine then stands their common folder in for them.
async function chooseFolder(path, picks = []) {
  const my = ++F.seq;
  F.folder = path; F.scan = null; F.scanning = null; F.resume = null; F.optOutOk = false; LS.set('quasar.folder', path); LS.set('quasar.picks', JSON.stringify(picks));
  showFolder(path); msg(); idleView();
  if (picks.length) { const el = $('#folder'); el.textContent = picks.length === 1 ? base(picks[0]) : picks.length + ' files'; el.title = picks.join('\n'); }
  const r = await API.findResumable(path).catch(() => null);
  if (my !== F.seq) return;
  if (r && state === 'idle') { showResume(r); doScan(my); return; }
  doScan(my);
}
function doScan(my = F.seq) {
  clearTimeout(scanTimer);
  const folder = F.folder; if (!folder) return Promise.resolve();
  const p = API.scanFolder(folder, S.recursive).then(rep => {
    if (my !== F.seq || folder !== F.folder) return;
    F.scan = rep; F.scanning = null;
    if (state === 'idle') { msg(folderNote()); idleView(); }
    showPhotos(folder);
    if (F.resume && state === 'paused') { F.before = eligible() + F.resume.saved_bytes; view.was = fmtS(F.before); shown = shownTarget = Math.max(0, F.before - F.resume.saved_bytes); }
  }).catch(e => {
    if (my !== F.seq) return;
    F.scan = null; F.scanning = null; msg(errText(e)); idleView();
  });
  F.scanning = p; if (state === 'idle') msg('Looking through your folder…'); idleView(); return p;
}
function showPhotos(folder) {
  const key = folder + '|' + S.recursive + '|' + LS.get('quasar.picks');
  if (F.photos === key) return;
  F.photos = key; setPhotos([]);
  API.thumbnails(folder, S.recursive).then(u => { if (F.photos === key) { setPhotos(u); if (!u.length) F.photos = null; } }).catch(() => { F.photos = null; });
}
const rescanSoon = () => { clearTimeout(scanTimer); scanTimer = setTimeout(() => { F.seq++; doScan(F.seq); }, 350); };
// Files and folders from the picker or a drop. One folder alone is just that folder.
async function choosePaths(paths) {
  try {
    const root = await API.select(paths); if (!root) return;
    const one = paths.length === 1 && base(paths[0]) === base(root);
    await chooseFolder(root, one ? [] : paths);
  } catch (e) { msg(errText(e)); idleView(); }
}
// The menu opens straight above the button that was clicked.
const pickMenu = show => {
  const m = $('#pickmenu'); m.hidden = !show;
  if (!show) return;
  const p = m.offsetParent, out = p.getBoundingClientRect(), b = document.querySelector('[data-pick]').getBoundingClientRect(), k = out.width / p.offsetWidth || 1;
  m.style.left = Math.max(8, (b.left + b.width / 2 - out.left) / k - m.offsetWidth / 2) + 'px';
};
async function pick(kind) {
  pickMenu(false);
  if (state !== 'idle' || F.busy) return;
  try {
    if (kind === 'folder') { const p = await API.pickFolder(); if (p) { await API.select([]); await chooseFolder(p); } return; }
    const files = await API.pickFiles(); if (files.length) await choosePaths(files);
  } catch (e) { msg(errText(e)); if (e.code === 'not_on_pc') view.shakeAt = performance.now(); }
}
document.addEventListener('click', e => { if (!e.target.closest('#pickmenu, [data-pick]')) pickMenu(false); }, true);
document.addEventListener('keydown', e => { if (e.key === 'Escape') pickMenu(false); });

/* ---------- settings ---------- */
const modeVal = () => document.querySelector('#mode input:checked').value;
function collect() {
  return { ...S, images: $('#tp').checked, videos: $('#tv').checked, recursive: $('#o-rec').checked,
    mode: modeVal() === 'lossless' ? 'Lossless' : modeVal() === 'smallest' ? { Lossy: { quality: +qr.value } } : 'VisuallyLossless', quick: modeVal() === 'quick', quality_threshold: null,
    video_codec_upgrade: $('#o-hevc').checked, strip_metadata: $('#o-gps').checked, heic_drop_auxiliary: $('#o-hdr').checked, backup: $('#so').checked };
}
function applyUi(s, keepBackup) {
  $('#tp').checked = s.images; $('#tv').checked = s.videos; $('#o-rec').checked = s.recursive;
  $('#o-hevc').checked = s.video_codec_upgrade; $('#o-gps').checked = s.strip_metadata; $('#o-hdr').checked = s.heic_drop_auxiliary;
  const m = s.mode, v = s.quick ? 'quick' : m === 'Lossless' ? 'lossless' : m === 'VisuallyLossless' ? 'invisible' : 'smallest';
  if (v === 'smallest') qr.value = Math.min(95, Math.max(30, m.Lossy.quality)); qsync();
  document.querySelector(`#mode input[value=${v}]`).checked = true; mode(v);
  if (!keepBackup) { $('#so').checked = $('[data-safe]').checked = s.backup; }
}
function onSettings(rescan) {
  S = collect(); F.optOutOk = false; if (state === 'idle') { msg(F.scanning ? 'Looking through your folder…' : folderNote()); idleView(); }
  clearTimeout(saveTimer); saveTimer = setTimeout(() => API.saveSettings({ ...S, backup: false }).catch(() => {}), 400);   // a safety copy is chosen per run and never saved
  if (rescan) rescanSoon();
}

/* ---------- one click: scan if needed, safety copy, compress ---------- */
async function startFlow() {
  if (F.busy) return;
  S = collect(); msg();
  if (!F.folder) { msg('Choose a folder first.'); return; }
  if (!S.images && !S.videos) { msg('Turn on Photos or Videos first.'); return; }
  F.busy = true; F.run = { phase: 'scan', live: true, done: 0, total: 0, saved: 0, backup: S.backup }; F.summary = null; F.finishing = false;
  pd = pt = 0; view.workSub = 'Looking through your folder'; setState('working'); sound('start');
  try {
    if (F.scanning) await F.scanning;
    if (!F.scan) throw Object.assign(new Error('scan'), { code: 'bad_folder' });
    F.before = eligible(); view.was = F.before ? fmtS(F.before) : '';
    if (!F.before) { F.run = null; setState('idle'); msg(folderNote()); idleView(); return; }
    shown = shownTarget = F.before; F.run.phase = 'backup'; view.workSub = S.backup ? 'Saving originals, then compressing' : 'Compressing';
    API.saveSettings({ ...S, backup: false }).catch(() => {});
    const r = await API.startRun(F.folder, S, S.backup);
    if (F.run) { F.run.total = r.total_files; F.run.phase = 'run'; view.workSub = 'Compressing'; view.workHint = 'Click the black hole to pause'; }
  } catch (e) {
    if (F.finishing || state === 'done') return;
    F.run = null; pd = pt = 0; setState('idle');
    if (e.code === 'resumable_exists') { const r = await API.findResumable(F.folder).catch(() => null); if (r) { showResume(r); return; } }
    msg(errText(e)); idleView();
  } finally { F.busy = false; }
}
async function doPause() {
  if (!F.run || state !== 'working') return;
  if (F.run.phase === 'scan' || F.run.phase === 'backup') { API.cancelRun().catch(() => {}); return; }   // still looking or writing the safety copy: stop, nothing has been changed yet
  if (F.run.phase !== 'run') return;
  setState('paused'); pausedCard(); sound('pause');
  try { await API.pauseRun(); } catch { if (state === 'paused') { setState('working'); } }
}
async function doResume() {
  if (F.busy) return;
  if (F.run && F.run.live) {
    F.busy = true; setState('working'); sound('resume'); view.workSub = 'Compressing';
    try { await API.resumeRun(); } catch (e) { setState('paused'); pausedCard(errText(e)); } finally { F.busy = false; }
    return;
  }
  // picked up from an earlier session: the engine continues the journal of this folder
  const r = F.resume; if (!r) return;
  F.busy = true; const was = S; S = { ...r.settings, backup: !r.backup_opted_out };
  F.run = { phase: 'backup', live: true, done: r.done_files, total: r.total_files, saved: r.saved_bytes, backup: !r.backup_opted_out };
  view.workSub = 'Compressing'; setState('working');
  try { await API.resumeInterrupted(r.folder); F.resume = null; if (F.run) F.run.phase = 'run'; }
  catch (e) { S = was; F.run = null; setState('paused'); pausedCard(errText(e)); }
  finally { F.busy = false; }
}
function showResume(r) {
  F.resume = r; F.run = { phase: 'run', live: false, done: r.done_files, total: r.total_files, saved: r.saved_bytes, backup: !r.backup_opted_out };
  applyUi({ ...r.settings, backup: !r.backup_opted_out }); S = collect();
  pd = pt = mapP(r.done_files, r.total_files); F.before = eligible() + r.saved_bytes; view.was = F.scan ? fmtS(F.before) : ''; shownTarget = shown = Math.max(0, F.before - r.saved_bytes);
  setState('paused'); pausedCard();
}

/* One video takes minutes, and the file count stands still meanwhile: say what is happening. */
setInterval(async () => {
  if (state !== 'working' || !F.run || F.run.phase !== 'run') return;
  const a = await API.activity().catch(() => null);
  if (state !== 'working' || !F.run || F.run.phase !== 'run') return;
  view.workSub = a ? a[0] + (a[1] == null ? '' : `  ·  ${a[1]}%`) : 'Compressing';
}, 1000);

/* ---------- engine events: they only store numbers; the frame loop draws them ---------- */
function onProgress(p) {
  const r = F.run; if (!r || F.finishing) return;
  r.done = Math.max(r.done, p.done); r.total = Math.max(p.total, r.done); r.saved = Math.max(r.saved, p.saved_bytes); r.phase = 'run'; view.workHint = 'Click the black hole to pause';   // a resumed run re-checks the safety copy first, which changes the hint
  pt = Math.max(pt, mapP(r.done, r.total)); shownTarget = Math.max(0, F.before - r.saved);
  if (state === 'paused') pausedCard();
}
function onBackup(b) {
  const r = F.run; if (!r || r.phase === 'run') return;
  r.phase = 'backup';
  const part = b.total_bytes ? b.done_bytes / b.total_bytes : 1;
  pt = Math.max(pt, 0.05 * part);
  view.workSub = b.stage === 'writing' && part < 1 ? `Saving your originals first  ·  ${Math.floor(part * 100)}% of ${fmtS(b.total_bytes)}` : 'Checking the safety copy. Big folders take a while.';
  view.workHint = 'Click the black hole to stop';
}
function onFinished(s) {
  F.summary = s; if (F.cancelling) { F.cancelling(s); return; }
  if (s.stopped_reason && s.stopped_reason !== 'cancelled') {   // disk full or an internal stop: a calm pause, the run can be resumed
    F.run = { ...(F.run || {}), phase: 'run', live: false, done: s.total.replaced + s.total.skipped, total: s.total.replaced + s.total.skipped + s.not_processed.length, saved: s.saved_bytes, backup: !!s.backup_zip };
    F.resume = { folder: s.folder, saved_bytes: s.saved_bytes, backup_opted_out: !s.backup_zip, settings: S, done_files: F.run.done, total_files: F.run.total };
    setState('paused'); pausedCard(s.stopped_reason === 'disk_full' ? 'The disk is full. Free some space, then resume.' : 'Something stopped the run. Nothing was lost. Resume to continue.'); return;
  }
  if (s.stopped_reason === 'cancelled') { F.run = null; pd = pt = 0; setState('idle'); msg(); rescanSoon(); return; }
  F.finishing = true; pt = 1; shownTarget = Math.max(0, F.before - s.saved_bytes);   // the whole folder before, minus what was really saved
}
function showDone() {
  const s = F.summary, saved = s.saved_bytes > 0 && s.total.replaced > 0, safe = !!s.undo_available && saved;
  const unreached = (s.not_processed || []).length, left = s.failed.length + s.skipped.length, before = F.before || s.total.bytes_before, after = Math.max(0, before - s.saved_bytes);
  const stuck = !saved && s.failed.length > 0;
  $('#dh').textContent = saved ? `${fmtS(before)} is now ${fmtS(after)}` : stuck ? 'Nothing could be shrunk' : F.stopped ? 'Stopped before anything changed' : 'Already as small as it gets';
  $('#dsub').textContent = stuck ? `${plural(s.failed.length, 'file', 'files')} couldn't be changed and ${s.failed.length === 1 ? 'was' : 'were'} left exactly as ${s.failed.length === 1 ? 'it was' : 'they were'}.` : !saved ? 'Nothing was changed.' : S.quick ? 'Not checked against the originals.' : s.backup_zip ? 'Nothing looks different. Your originals are in a safety copy.' : 'Nothing looks different.';
  const cap = (saved && s.backup_zip ? 'The space comes back once the safety copy is deleted.' : '') + (left && saved ? ` ${plural(left, 'file was', 'files were')} left as ${left === 1 ? 'it was' : 'they were'}.` : '');
  const dc = $('#dcap'); dc.textContent = (cap + (unreached ? ` Stopped early: ${plural(unreached, 'file', 'files')} not reached.` : '')).trim(); vis(dc, !!dc.textContent);
  const zip = $('#dzip'); zip.textContent = safe && s.backup_zip ? `Safety copy: ${s.backup_zip}` : ''; vis(zip, safe && !!s.backup_zip);
  const free = document.querySelector('[data-free]'), undo = document.querySelector('[data-undo]');
  free.textContent = 'Delete safety copy'; free.disabled = false; undo.textContent = 'Undo'; undo.disabled = false; F.freeArmed = 0;
  vis(free, safe); vis(undo, safe);
  if (!saved && s.undo_available) API.deleteBackup(s.path).catch(() => {});   // nothing changed, so the safety copy is not needed: do not leave a zip behind
  const f = fmt(after); view.num = f.num; view.unit = f.unit; view.tag = saved ? 'SWALLOWED FOR GOOD' : 'LEFT AS THEY WERE'; view.was = fmtS(before);
  const cut = saved ? Math.round(s.saved_bytes / before * 100) : 0; view.less = saved ? `${cut || 'under 1'}% smaller` : '';
  p = 1; E = 1; setState('done'); sound('done'); F.finishing = false; F.stopped = false;
  if (safe && $('#o-compare').checked) openCompare();
}

/* ---------- before / after: one compressed photo beside its original ---------- */
const C = { n: 0, zoom: false, seq: 0 };
const retry = async call => { for (let i = 0; ; i++) { try { return await call(); } catch (e) { if (e.code !== 'busy' || i > 12) throw e; await new Promise(r => setTimeout(r, 150)); } } };   // the engine's phase flips to finished just after run_finished
function openCompare() {
  C.n = Math.floor(Math.random() * 1e6); C.zoom = false;
  vis(els.done, false); vis(els.cmp, true); loadPair();
}
function closeCompare() { C.seq++; vis(els.cmp, false); if (state === 'done') vis(els.done, true); }
async function loadPair() {
  const my = ++C.seq, stage = $('#cstage'), next = document.querySelector('[data-cnext]'), zoom = document.querySelector('[data-czoom]');
  stage.classList.add('loading'); next.disabled = zoom.disabled = true; $('#cinfo').textContent = '\u00a0';
  zoom.textContent = C.zoom ? 'Whole photo' : 'Zoom in';
  const r = await retry(() => API.compare(F.summary.path || F.summary.folder, C.n, C.zoom)).catch(() => null);
  if (my !== C.seq) return;
  if (!r) { closeCompare(); return; }   // no photo to show (videos only, or nothing shrank)
  const before = $('#cbefore'), after = $('#cafter');
  before.src = r.before; after.src = r.after;
  await Promise.all([before.decode(), after.decode()]).catch(() => {});
  if (my !== C.seq) return;
  $('#crange').value = 50; slide();
  $('#cinfo').textContent = `${r.name}  ·  ${fmtS(r.before_bytes)} is now ${fmtS(r.after_bytes)}${S.mode === 'Lossless' ? '  ·  same pixels' : ''}`;
  stage.classList.remove('loading'); next.disabled = r.choices < 2; zoom.disabled = false;
}
function slide() { const v = $('#crange').value; $('#cbefore').style.clipPath = `inset(0 ${100 - v}% 0 0)`; $('#cline').style.left = v + '%'; }
$('#crange').addEventListener('input', slide);

async function leaveDone(note) {
  F.run = null; F.summary = null; F.finishing = false; pd = pt = 0; setState('idle'); msg(note); F.seq++; F.scan = null; idleView(); doScan(F.seq);
}
async function freeCopy(b) {
  if (!F.summary || b.disabled) return;
  if (!F.freeArmed || Date.now() - F.freeArmed > 4000) { F.freeArmed = Date.now(); b.textContent = 'Click again to delete for good'; return; }
  b.disabled = true; b.textContent = 'Deleting…';
  try { await retry(() => API.deleteBackup(F.summary.path)); F.summary.undo_available = false; b.textContent = 'Safety copy deleted'; vis(document.querySelector('[data-undo]'), false); vis($('#dzip'), false); const dc = $('#dcap'); dc.textContent = 'The space is back.'; vis(dc, true); }
  catch (e) { b.disabled = false; F.freeArmed = 0; b.textContent = 'Delete safety copy'; const dc = $('#dcap'); dc.textContent = "Couldn't delete the safety copy. It is still there."; vis(dc, true); }
}
async function undoDone(b) {
  if (!F.summary || b.disabled) return;
  const free = document.querySelector('[data-free]'), path = F.summary.path; b.disabled = free.disabled = true; b.textContent = 'Restoring…';
  try {
    const rep = await retry(() => API.undoRun(path));
    if (rep.failures && rep.failures.length) { b.disabled = false; free.disabled = false; b.textContent = 'Undo'; const dc = $('#dcap'); dc.textContent = `${plural(rep.failures.length, 'file', 'files')} couldn't be restored (in use?). Close other programs and try Undo again.`; vis(dc, true); return; }
    API.deleteBackup(path).catch(() => {});   // everything is restored: the zip would only take up space
    F.photos = null; leaveDone('Originals are back, exactly as they were.');
  } catch (e) { b.disabled = false; free.disabled = false; b.textContent = 'Undo'; const dc = $('#dcap'); dc.textContent = errText(e); vis(dc, true); }
}
/* Cancel on the paused card: keep what is done, go to the same end screen as a finished run. */
async function cancelRun(b) {
  if (F.busy || b.disabled) return;
  F.busy = true; b.disabled = true; b.textContent = 'Finishing up…';
  try {
    let s;
    if (F.run && F.run.live) {
      const finished = new Promise(res => { F.cancelling = res; });
      await API.cancelRun().catch(e => { if (e.code !== 'busy') throw e; });
      s = await finished; F.cancelling = null;
      await retry(() => API.closeRun(F.folder));
    } else {   // picked up from an earlier session: nothing is running, just close its books
      const r = F.resume; if (!r) throw Object.assign(new Error('x'), { code: 'not_resumable' });
      await retry(() => API.closeRun(r.folder));
      s = { folder: r.folder, path: r.folder, saved_bytes: r.saved_bytes, total: { replaced: r.saved_bytes > 0 ? r.done_files : 0, bytes_before: F.before }, failed: [], skipped: [], not_processed: new Array(r.remaining_files), backup_zip: r.backup_zip, undo_available: !!r.backup_zip && !r.backup_opted_out };
    }
    F.resume = null; F.summary = s; F.stopped = true; F.finishing = true; pt = 1; shownTarget = Math.max(0, F.before - s.saved_bytes);
  } catch (e) { F.cancelling = null; pausedCard(errText(e)); }
  finally { F.busy = false; }
}

/* ---------- frame loop ---------- */
function go() {
  if (!els.opts.classList.contains('hide')) { els.opts.classList.add('hide'); return; }
  if (state === 'idle') startFlow(); else if (state === 'working') doPause(); else if (state === 'paused') doResume();
}
function fit() { const s = API.win ? Math.min(innerWidth / W, innerHeight / H) : Math.min(1, (innerWidth - 20) / W, (innerHeight - 72) / H); $('#win').style.transform = `scale(${s})`; $('#fit').style.width = W * s + 'px'; $('#fit').style.height = H * s + 'px'; }

function frame(now) {
  const dt = Math.min(.05, (now - last) / 1000); last = now;
  if (state === 'working' || (state === 'paused' && F.finishing)) {
    pd += (pt - pd) * (1 - Math.exp(-dt * 3.2)); p = clamp(pd); E = ease(p);
    shown += (shownTarget - shown) * (1 - Math.exp(-dt * 5)); const f = fmt(shown); view.num = f.num; view.unit = f.unit;
    if (F.finishing && pd > .985) showDone();
  } else if (state === 'paused') { p = clamp(pd); E = ease(p); shown += (shownTarget - shown) * (1 - Math.exp(-dt * 5)); const f = fmt(shown); view.num = F.scan ? f.num : '…'; view.unit = f.unit; }
  else if (state === 'idle') { p = 0; E = 0; }
  if (state !== 'paused' && !calm) T += dt;
  tw += dt;
  const target = state === 'idle' || state === 'working' ? 1 : 0; WP += (target - WP) * (1 - Math.exp(-dt * (target ? 3.2 : 8)));
  if (state !== 'paused') { sx = lerp(sx, mx, .12); sy = lerp(sy, my, .12); }
  ctx.setTransform(2, 0, 0, 2, 0, 0); ctx.clearRect(0, 0, W, H); ctx.globalAlpha = 1; ctx.globalCompositeOperation = 'source-over';
  D.hole.draw(T);
  shade('hole', T);
  requestAnimationFrame(frame);
}

c2.addEventListener('click', go);
c2.addEventListener('keydown', e => { if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); go(); } });
c2.addEventListener('pointermove', e => { const r = c2.getBoundingClientRect(); mx = (e.clientX - r.left) / r.width * W; my = (e.clientY - r.top) / r.height * H; });
document.addEventListener('click', e => {
  const b = e.target.closest('button'); if (!b) return;
  if ('opt' in b.dataset) els.opts.classList.remove('hide');
  else if ('close' in b.dataset) els.opts.classList.add('hide');
  else if ('resume' in b.dataset) doResume();
  else if ('cancel' in b.dataset) cancelRun(b);
  else if ('cok' in b.dataset) closeCompare();
  else if ('cnext' in b.dataset) { C.n++; loadPair(); }
  else if ('czoom' in b.dataset) { C.zoom = !C.zoom; loadPair(); }
  else if (b.dataset.win) winButton(b.dataset.win);
  else if ('undo' in b.dataset) undoDone(b);
  else if ('new' in b.dataset) leaveDone('');
  else if ('free' in b.dataset) freeCopy(b);
  else if ('pick' in b.dataset) { if (state === 'idle' && !F.busy) pickMenu($('#pickmenu').hidden); }
  else if (b.dataset.choose) pick(b.dataset.choose);
});

/* ---------- the window: it has no frame, these are its buttons ---------- */
function winButton(what) {
  if (!API.win) return;
  (what === 'min' ? API.win.minimize() : what === 'max' ? API.win.toggleMaximize() : API.win.close()).catch(() => {});
}
if (API.win) document.documentElement.classList.add('app');
addEventListener('resize', () => { if (API.win) API.win.isMaximized().then(m => document.documentElement.classList.toggle('max', m)).catch(() => {}); });
addEventListener('keydown', e => { if (e.key === 'Escape' && !els.cmp.classList.contains('hide')) closeCompare(); });
$('#o-sounds').checked = LS.get('quasar.sounds') !== '0';
$('#o-sounds').addEventListener('change', e => { LS.set('quasar.sounds', e.target.checked ? '1' : '0'); });
$('#o-compare').checked = LS.get('quasar.compare') !== '0';
$('#o-compare').addEventListener('change', e => LS.set('quasar.compare', e.target.checked ? '1' : '0'));

/* nothing on screen is a file: no right-click menu, nothing to drag out */
addEventListener('contextmenu', e => e.preventDefault());
addEventListener('dragstart', e => e.preventDefault());

/* ---------- options ---------- */
const QCAP = { lossless: 'Same pixels, packed tighter. Nothing about your photos changes. The savings are modest. Videos are left alone.',
  invisible: "Drops detail your eyes can't pick up. Usually saves a lot more, and you won't see a difference.",
  smallest: 'Biggest savings. Some fine detail is lost, and you choose how much below.',
  quick: 'No safety checks, for speed. A crash or a bad result can ruin files, so keep your own copy of this folder.' };
function mode(v) { $('#qcap').textContent = QCAP[v]; $('#detail').classList.toggle('on', v === 'smallest'); $('#dq').checked = v === 'lossless'; }
document.querySelectorAll('#mode input').forEach(i => i.addEventListener('change', () => { mode(i.value); onSettings(); }));
$('#dq').addEventListener('change', e => { const v = e.target.checked ? 'lossless' : 'invisible'; document.querySelector(`#mode input[value=${v}]`).checked = true; mode(v); onSettings(); });
const qr = $('#qr'), qv = $('#qv'), qsync = () => { qv.textContent = qr.value; qr.style.setProperty('--v', (qr.value - 30) / 65 * 100 + '%'); };
qr.addEventListener('input', () => { qsync(); onSettings(); }); qsync(); mode('lossless');
$('#so').addEventListener('change', e => { document.querySelector('[data-safe]').checked = e.target.checked; onSettings(); });
document.querySelector('[data-safe]').addEventListener('change', e => { $('#so').checked = e.target.checked; onSettings(); });
['#tp', '#tv', '#o-hevc', '#o-gps', '#o-hdr'].forEach(q => $(q).addEventListener('change', () => onSettings()));
$('#o-rec').addEventListener('change', () => onSettings(true));
$('#tp').addEventListener('change', idleView); $('#tv').addEventListener('change', idleView);
addEventListener('resize', fit);

/* ---------- boot ---------- */
async function boot() {
  fit(); setState('idle'); requestAnimationFrame(frame);
  S = collect();
  await Promise.all([
    API.on('progress', onProgress), API.on('backup_progress', onBackup), API.on('run_finished', onFinished),
    API.on('undo_progress', () => {}), API.on('run_state', () => {}),
    API.onDrop(paths => { if (paths.length && state === 'idle' && !F.busy) choosePaths(paths); }),
  ]).catch(() => {});
  const saved = await API.getSettings().catch(() => null);
  if (saved) {
    // Lossless is the default: the engine's own default is "Invisible", so the very first launch starts on Perfect.
    if (!LS.get('quasar.seen')) { saved.mode = 'Lossless'; LS.set('quasar.seen', '1'); }
    saved.backup = false; applyUi(saved); S = collect(); if (state === 'idle') msg();
  }
  const st = await API.getState().catch(() => null);
  if (st && (st.phase === 'running' || st.phase === 'paused' || st.phase === 'backing_up') && st.folder) {   // the page was reloaded mid-run: pick it up
    F.folder = st.folder; showFolder(st.folder);
    await doScan(F.seq); F.before = eligible(); shown = shownTarget = F.before; view.was = fmtS(F.before);
    F.run = { phase: st.phase === 'backing_up' ? 'backup' : 'run', live: true, done: 0, total: 0, saved: 0, backup: true }; pd = pt = .05;
    setState(st.phase === 'paused' ? 'paused' : 'working'); if (state === 'paused') pausedCard();
    return;
  }
  // Picked files come back as picks, never as the whole folder that holds them.
  let picks = []; try { picks = JSON.parse(LS.get('quasar.picks') || '[]'); } catch (e) {}
  let folder = picks.length ? await API.select(picks).catch(() => null) : LS.get('quasar.folder');
  if (!folder) { picks = []; folder = await API.defaultFolder().catch(() => null); }
  if (folder) await chooseFolder(folder, picks); else { $('#folder').textContent = 'Choose a folder…'; view.num = '0.0'; }
}
boot();
