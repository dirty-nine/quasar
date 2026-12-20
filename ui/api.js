/* ---------- engine bridge: one function per Tauri command, plus events.
   Inside the app the transport is Tauri's global IPC. */
const API = (() => {
  const tauri = window.__TAURI__, mock = window.__QUASAR_MOCK__;
  const t = tauri ? { invoke: (c, a) => tauri.core.invoke(c, a), listen: (e, cb) => tauri.event.listen(e, ev => cb(ev.payload)) } : mock;
  const fail = e => { const m = e && typeof e === 'object' && 'message' in e ? e : { message: String(e || 'Something went wrong.') }; return Object.assign(new Error(m.message), { code: m.code || 'internal' }); };
  const call = (cmd, args) => { try { return Promise.resolve(t.invoke(cmd, args)).catch(e => { throw fail(e); }); } catch (e) { return Promise.reject(fail(e)); } };
  return {
    live: !!tauri,
    pickFolder: () => call('pick_folder'),
    pickFiles: () => call('pick_files'),
    select: paths => call('select_files', { paths }),
    defaultFolder: () => call('default_folder'),
    getState: () => call('get_state'),
    scanFolder: (path, recursive) => call('scan_folder', { path, recursive }),
    getSettings: () => call('get_settings'),
    saveSettings: settings => call('save_settings', { settings }),
    startRun: (path, settings, backup) => call('start_run', { path, settings, backup: backup ? { type: 'create' } : { type: 'opt_out', confirmed: true }, discard_resumable: false }),
    pauseRun: () => call('pause_run'),
    resumeRun: () => call('resume_run'),
    cancelRun: () => call('cancel_run'),
    undoRun: path => call('undo_run', path === undefined ? undefined : { path }),
    deleteBackup: path => call('delete_backup', path === undefined ? undefined : { path }),
    findResumable: path => call('find_resumable', { path }),
    thumbnails: (path, recursive) => call('thumbnails', { path, recursive }),
    compare: (path, n, zoom) => call('compare', { path, n, zoom }),
    closeRun: path => call('close_run', { path }),
    activity: () => call('activity'),
    win: tauri && tauri.window ? tauri.window.getCurrentWindow() : null,
    findUndoable: path => call('find_undoable', { path }),
    resumeInterrupted: path => call('resume_interrupted', { path }),
    on: (ev, cb) => Promise.resolve(t.listen(ev, cb)),
    onDrop: cb => Promise.resolve(t.listen('tauri://drag-drop', p => cb((p && p.paths) || []))),
  };
})();
