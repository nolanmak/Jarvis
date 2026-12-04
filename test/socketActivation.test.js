// The dashboard adopts the listening socket systemd passes
// (augmentagent-dashboard.socket), so a dashboard restart queues requests in
// the kernel backlog instead of refusing them (cloudflared would answer 502).
const test = require('node:test');
const assert = require('node:assert/strict');
const path = require('node:path');
const http = require('node:http');
const { spawn } = require('node:child_process');
const { activatedFd } = require('../dist/socketActivation');

test('fd 3 is used only when LISTEN_PID names this process', () => {
  assert.equal(activatedFd({ LISTEN_PID: '42', LISTEN_FDS: '1' }, 42), 3);
  assert.equal(activatedFd({ LISTEN_PID: '41', LISTEN_FDS: '1' }, 42), null);
  assert.equal(activatedFd({ LISTEN_FDS: '1' }, 42), null);
  assert.equal(activatedFd({}, 42), null);
  assert.equal(activatedFd({ LISTEN_PID: '42', LISTEN_FDS: '0' }, 42), null);
  assert.equal(activatedFd({ LISTEN_PID: '42', LISTEN_FDS: 'x' }, 42), null);
});

// Python binds + listens, connects a client BEFORE node exists (the restart
// gap), then execs node with the socket on fd 3 and LISTEN_PID = its own pid
// (exec keeps the pid), exactly as systemd hands it over.
const LAUNCHER = `
import os, socket, sys
s = socket.socket(); s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(("127.0.0.1", 0)); s.listen(16)
port = s.getsockname()[1]
expect = int(sys.argv[2]) if sys.argv[2] != "same" else port
early = socket.create_connection(("127.0.0.1", port))
early.sendall(b"GET /early HTTP/1.0\\r\\nHost: x\\r\\n\\r\\n")
os.dup2(s.fileno(), 3); os.set_inheritable(3, True)
os.environ.update(LISTEN_PID=str(os.getpid()), LISTEN_FDS="1", PORT=str(port), EXPECT=str(expect))
print(port, flush=True)
os.set_inheritable(early.fileno(), True)
os.environ["EARLY_FD"] = str(early.fileno())
os.execvp("node", ["node", sys.argv[1]])
`;
const CHILD = path.join(__dirname, 'fixtures', 'socketActivationChild.js');

function launch(expect) {
  return new Promise((resolve, reject) => {
    const child = spawn('python3', ['-c', LAUNCHER, CHILD, expect], { stdio: ['ignore', 'pipe', 'inherit'] });
    let out = '';
    child.stdout.on('data', (d) => {
      out += d;
      const lines = out.split('\n');
      if (lines.length >= 3) resolve({ child, port: Number(lines[0]), report: JSON.parse(lines[1]) });
    });
    child.on('exit', (code) => reject(new Error(`child exited ${code}: ${out}`)));
  });
}

test('adopts the passed socket and serves a connection queued before startup', async () => {
  const { child, port, report } = await launch('same');
  try {
    assert.equal(report.activated, true);
    assert.equal(report.port, port);
    assert.equal(report.earlyStatus, 200, 'the queued request is answered, not refused');
    const body = await new Promise((resolve, reject) => {
      http.get({ host: '127.0.0.1', port, path: '/' }, (res) => {
        let b = ''; res.on('data', (d) => (b += d)); res.on('end', () => resolve(b));
      }).on('error', reject);
    });
    assert.equal(body, 'ok');
    assert.equal(report.envCleared, true, 'children never see LISTEN_*');
  } finally { child.kill(); }
});

test('a passed socket on another port is not served; the configured port is bound', async () => {
  const { child, port, report } = await launch('0');
  try {
    assert.equal(report.activated, false);
    assert.notEqual(report.port, port);
  } finally { child.kill(); }
});
