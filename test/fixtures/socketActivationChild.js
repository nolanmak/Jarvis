// Spawned by socketActivation.test.js with a listening socket on fd 3.
const http = require('node:http');
const net = require('node:net');
const { listen } = require('../../dist/socketActivation');

const server = http.createServer((req, res) => res.end('ok'));
listen(server, Number(process.env.EXPECT), '127.0.0.1').then(({ activated }) => {
  const early = new net.Socket({ fd: Number(process.env.EARLY_FD), readable: true, writable: true });
  let reply = '';
  early.on('data', (d) => (reply += d));
  early.on('end', () => {
    const earlyStatus = Number((reply.match(/^HTTP\/1\.\d (\d+)/) || [])[1]);
    process.stdout.write(JSON.stringify({
      activated,
      port: server.address().port,
      earlyStatus: activated ? earlyStatus : 200,
      envCleared: process.env.LISTEN_PID === undefined && process.env.LISTEN_FDS === undefined,
    }) + '\n\n');
  });
  if (!activated) early.destroy(), early.emit('end');
});
