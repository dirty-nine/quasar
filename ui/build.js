/* Builds the app UI.
   ui/dist/index.html + app.js  -> what Tauri packages (real engine only; the demo backend is refused here). */
const fs = require('fs'), path = require('path');
const d = __dirname, read = f => fs.readFileSync(path.join(d, f), 'utf8');
const head = read('head.html'), parts = ['core.js', 'scene.js', 'api.js'], mainJs = read('main.js');
const app = parts.map(read).join('\n') + '\n' + mainJs + '\n';
if (/__QUASAR_MOCK__\s*=/.test(app)) throw new Error('the demo backend must never be part of the app bundle');
const dist = path.join(d, 'dist'); fs.mkdirSync(dist, { recursive: true });
fs.writeFileSync(path.join(dist, 'app.js'), app);
fs.writeFileSync(path.join(dist, 'index.html'), head.replace('@@SCRIPT@@', '<script src="app.js"></script>') + '</body>\n</html>\n');
const bad = fs.readdirSync(dist).filter(f => /mock/i.test(fs.readFileSync(path.join(dist, f), 'utf8')) && /__QUASAR_MOCK__\s*=/.test(fs.readFileSync(path.join(dist, f), 'utf8')));
if (bad.length) throw new Error('demo backend found in ui/dist: ' + bad);
console.log('built ui/dist (' + app.length + ' bytes js)');
