// Isolated fictional vault for browser tests. It runs the release build of the Rust server with
// every OBSI_* setting given here, so `.env` is never used and no model is called.
'use strict';

const {spawn} = require('node:child_process');
const fs = require('node:fs');
const http = require('node:http');
const os = require('node:os');
const path = require('node:path');
const {DatabaseSync} = require('node:sqlite');

const APP_PORT = 8771;
const OTHER_PORT = 8772;
const SETUP_PORT = 8773;
const binary = process.env.OBSI_BINARY || path.join(__dirname, '..', 'target', 'release', 'obsi-onto');

const root = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'obsi-browser-')));
const vault = path.join(root, 'vault');
const data = path.join(root, 'data');
fs.mkdirSync(vault);
fs.writeFileSync(path.join(vault, 'Security.md'),
  '# Security fixture\n\nSecurity fixture: <img src=x onerror="window.__obsiXSS=1">\n\n[[Other]]');
fs.writeFileSync(path.join(vault, 'Other.md'), '# Other\n\nSecurity fixture evidence.');

const env = {
  ...process.env,
  BROWSER: 'true',
  OBSI_DATA_DIR: data,
  OBSI_EMBEDDING: 'local',
  OBSI_EMBED_DIM: '384',
  OBSI_EMBED_MODEL: 'sentence-transformers/paraphrase-multilingual-MiniLM-L12-v2',
  OBSI_EMBED_URL: '',
  OBSI_EMBED_API_KEY: '',
  OBSI_ALLOW_EXTERNAL_EMBEDDING: '',
  OBSI_LLM_URL: '',
  OBSI_LLM_MODEL: '',
  OBSI_LLM_API_KEY: '',
  OBSI_ALLOW_EXTERNAL_GENERATION: '',
  OBSI_ALLOW_EXTERNAL_SUGGESTIONS: '',
};
function start(port) {
  return spawn(binary, ['--port', String(port)], {env, stdio: ['ignore', 'inherit', 'inherit']});
}

async function call(port, method, route, token, body) {
  const headers = {'Content-Type': 'application/json'};
  if (token) headers['X-Obsi-Token'] = token;
  const response = await fetch(`http://127.0.0.1:${port}${route}`,
    {method, headers, body: body && JSON.stringify(body)});
  if (!response.ok) throw new Error(`${method} ${route}: ${response.status} ${await response.text()}`);
  return response.json();
}

async function until(check) {
  const deadline = Date.now() + 20000;
  while (Date.now() < deadline) {
    try {
      if (await check()) return;
    } catch {
      // The server is not listening yet.
    }
    await new Promise(resolve => setTimeout(resolve, 100));
  }
  throw new Error('The browser fixture server did not become ready.');
}

function exited(child) {
  return new Promise(resolve => child.once('exit', resolve));
}

// Connect and index the vault, then save one answer and make it 100 days old. This runs on a
// separate port, so Playwright starts only after the fixture is ready.
async function prepare() {
  const setup = start(SETUP_PORT);
  try {
    let token;
    await until(async () => (token = (await call(SETUP_PORT, 'GET', '/api/session')).token));
    await call(SETUP_PORT, 'POST', '/api/vault', token, {path: vault, excludes: []});
    await until(async () => {
      const status = await call(SETUP_PORT, 'GET', '/api/status', token);
      return status.counts.ready === 2 && !status.task;
    });
    const old = await call(SETUP_PORT, 'POST', '/api/ask', token,
      {question: 'Security fixture', mode: 'lexical', generate: false});
    const created = new Date(Date.now() - 100 * 86400000).toISOString().replace('Z', '000+00:00');
    const db = new DatabaseSync(path.join(data, 'index.sqlite3'));
    db.prepare("UPDATE runs SET created_at=?, payload=json_set(payload, '$.created_at', ?) WHERE id=?")
      .run(created, created, old.id);
    db.close();
  } finally {
    setup.kill('SIGTERM');
    await exited(setup);
  }
}

async function main() {
  await prepare();
  const other = http.createServer((request, response) => {
    response.writeHead(200, {'Content-Type': 'text/html'});
    response.end('<!doctype html><title>Other website</title><p>Untrusted origin fixture</p>');
  });
  other.listen(OTHER_PORT, '127.0.0.1');
  const app = start(APP_PORT);
  const stop = () => app.kill('SIGTERM');
  process.on('SIGINT', stop);
  process.on('SIGTERM', stop);
  const code = await exited(app);
  other.close();
  fs.rmSync(root, {recursive: true, force: true});
  process.exit(code ?? 0);
}

main().catch(error => {
  console.error(error);
  fs.rmSync(root, {recursive: true, force: true});
  process.exit(1);
});
