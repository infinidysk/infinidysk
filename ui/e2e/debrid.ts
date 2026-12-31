// The simulated debrid services for one test: `crates/testkit/examples/fake-debrid.rs`, on loopback ports of its own.
// The server under test sends every debrid request there. No real service is ever reached.

import { type ChildProcess, spawn } from "node:child_process";
import { existsSync } from "node:fs";
import { type AddressInfo, createServer } from "node:net";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import type { components } from "../src/api/schema";

const BIN = join(resolve(fileURLToPath(new URL(".", import.meta.url)), "../.."), "target/debug/examples/fake-debrid");
const READY_MS = 15_000;

/** What the simulated accounts accept as a token. */
export const TOKENS: Record<components["schemas"]["DebridService"], string> = {
  torbox: "placeholder-torbox-token",
  real_debrid: "placeholder-real-debrid-token",
};

/** A torrent both services know. */
export interface Pack {
  hash: string;
  magnet: string;
  files: { index: number; path: string; size: number }[];
}

export interface Simulator {
  /** The value of the server's variable that names the simulated services. */
  addresses: string;
  /** Makes a torrent that both services have cached. */
  pack: (pack: { name: string; files: { path: string; size: number }[] }) => Promise<Pack>;
  /** The torrent file of a pack. */
  torrent: (hash: string) => Promise<Buffer>;
  /** Runs one command from the list at the top of the simulator's source. */
  run: (service: "torbox" | "real-debrid", command: unknown) => Promise<unknown>;
  stop: () => Promise<void>;
}

const running = new Set<ChildProcess>();
process.on("exit", () => {
  for (const child of running) child.kill("SIGKILL");
});

/** Free loopback ports. All are held until the last one is known, so they differ. */
async function freePorts(count: number): Promise<number[]> {
  const servers = await Promise.all(
    Array.from({ length: count }, async () => {
      const server = createServer();
      await new Promise<void>((done, fail) => server.once("error", fail).listen(0, "127.0.0.1", done));
      return server;
    }),
  );
  const ports = servers.map((server) => (server.address() as AddressInfo).port);
  await Promise.all(servers.map((server) => new Promise((done) => server.close(done))));
  return ports;
}

/** Starts both services. Another process can take a port in between, so a start that fails gets new ones. */
export async function startSimulator(): Promise<Simulator> {
  if (!existsSync(BIN)) throw new Error(`no simulator at ${BIN}; run "cargo build -p infinidysk-testkit --example fake-debrid"`);
  for (let attempt = 1; ; attempt++) {
    const simulator = await tryStart();
    if (simulator) return simulator;
    if (attempt === 3) throw new Error("the simulated debrid services did not start");
  }
}

async function tryStart(): Promise<Simulator | null> {
  const names = ["--control-port", "--torbox-port", "--torbox-files-port", "--real-debrid-port", "--real-debrid-files-port"];
  const ports = await freePorts(names.length);
  const [control, torbox, , realDebrid] = ports.map((port) => `http://127.0.0.1:${port}`);
  const child = spawn(BIN, names.flatMap((name, i) => [name, String(ports[i])]), { env: { PATH: process.env.PATH ?? "" }, stdio: "ignore" });
  running.add(child);
  const ended = new Promise<void>((done) => {
    child.once("exit", () => done());
    child.once("error", () => done());
  });
  void ended.then(() => running.delete(child));
  let gone = false;
  void ended.then(() => {
    gone = true;
  });
  const stop = async () => {
    child.kill("SIGKILL");
    await ended;
  };
  const deadline = Date.now() + READY_MS;
  while (!gone && Date.now() < deadline) {
    // The control API starts last, so both services are up once it answers.
    const answer = await fetch(`${control}/torbox/state`, { signal: AbortSignal.timeout(2_000) }).catch(() => null);
    if (answer?.ok) {
      const post = async (path: string, body: unknown) => {
        const reply = await fetch(`${control}/${path}`, { method: "POST", body: JSON.stringify(body) });
        if (!reply.ok) throw new Error(`the simulator refused ${path}: ${await reply.text()}`);
        return reply.json();
      };
      return {
        addresses: `torbox=${torbox},real_debrid=${realDebrid}`,
        pack: async (pack) => (await post("packs", pack)) as Pack,
        torrent: async (hash) => Buffer.from(await (await fetch(`${control}/packs/${hash}.torrent`)).arrayBuffer()),
        run: (service, command) => post(service, command),
        stop,
      };
    }
    await new Promise((wait) => setTimeout(wait, 50));
  }
  await stop();
  return null;
}
