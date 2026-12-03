// systemd socket activation for the dashboard listener.
//
// augmentagent-dashboard.socket owns 127.0.0.1:<DASHBOARD_PORT>, so the port
// stays open while the dashboard restarts: requests that arrive in the gap
// wait in the kernel backlog and are served by the new process instead of
// being refused (cloudflared would answer them with a 502). Without a passed
// socket (macOS, `npm run dev`, a manual run) the port is bound as before.
import type { Server } from "http";
import type { AddressInfo, ListenOptions } from "net";

/** First descriptor systemd passes (SD_LISTEN_FDS_START). */
const LISTEN_FDS_START = 3;

/** fd 3 when systemd passed this process a socket (sd_listen_fds), else null. */
export function activatedFd(env: NodeJS.ProcessEnv, pid: number): number | null {
  const listenPid = env.LISTEN_PID ?? "";
  if (!/^\d+$/.test(listenPid) || Number(listenPid) !== pid) return null;
  const count = Number(env.LISTEN_FDS);
  if (!Number.isInteger(count) || count < 1) return null;
  return LISTEN_FDS_START;
}

function sameHost(actual: string, wanted: string): boolean {
  const norm = (h: string) => {
    const lower = h.toLowerCase().replace(/^::ffff:/, "");
    return lower === "localhost" ? "127.0.0.1" : lower;
  };
  return norm(actual) === norm(wanted);
}

function listenOn(server: Server, options: ListenOptions): Promise<void> {
  return new Promise((resolve, reject) => {
    const onError = (err: Error) => reject(err);
    server.once("error", onError);
    server.listen(options, () => {
      server.off("error", onError);
      resolve();
    });
  });
}

/**
 * Listen on the systemd-passed socket when it is bound to exactly host:port,
 * else bind host:port. A passed socket on any other address is never served.
 * LISTEN_* is removed from the environment so spawned children ignore it.
 */
export async function listen(
  server: Server,
  port: number,
  host: string,
  env: NodeJS.ProcessEnv = process.env,
  pid: number = process.pid,
): Promise<{ activated: boolean }> {
  const fd = activatedFd(env, pid);
  delete env.LISTEN_PID;
  delete env.LISTEN_FDS;
  delete env.LISTEN_FDNAMES;
  if (fd !== null) {
    try {
      await listenOn(server, { fd } as ListenOptions);
      const address = server.address() as AddressInfo | null;
      if (address && address.port === port && sameHost(address.address, host)) {
        return { activated: true };
      }
      console.warn(
        `[dashboard] passed socket is ${address?.address}:${address?.port}, not ${host}:${port}; binding instead`,
      );
      await new Promise<void>((resolve) => server.close(() => resolve()));
    } catch (err) {
      console.warn(`[dashboard] passed socket unusable (${(err as Error).message}); binding instead`);
    }
  }
  await listenOn(server, { port, host });
  return { activated: false };
}
