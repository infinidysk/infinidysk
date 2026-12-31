// Starts the real server binary for one test, on its own folder inside the test's output
// folder. Nothing here reaches a Usenet provider or a folder outside `dir`.

import { type ChildProcess, spawn } from "node:child_process";
import { copyFileSync, createWriteStream, existsSync, mkdirSync, readdirSync, readFileSync, statSync } from "node:fs";
import { join, resolve } from "node:path";
import { finished } from "node:stream/promises";
import { fileURLToPath } from "node:url";

const repo = resolve(fileURLToPath(new URL(".", import.meta.url)), "../..");
/**
 * Which server runs. Both paths are fixed: no variable names another binary.
 *  - `debug`: what `cargo build --bin infinidysk` makes. It reads `ui/dist` from disk. The suite runs this one.
 *  - `release-copy`: a copy of what `cargo build --profile ci-release -p infinidysk` makes, which embeds the
 *    UI. Only the copy runs, inside the test's folder, so whatever a release build does beside its own file
 *    happens there. The release smoke test is its one user.
 */
export type Build = "debug" | "release-copy";
/** Nothing listens on the discard port, so a test without the simulator cannot reach a debrid service either. */
const NO_DEBRID = "torbox=http://127.0.0.1:9,real_debrid=http://127.0.0.1:9";
const DEBUG_BIN = join(repo, "target/debug/infinidysk");
const RELEASE_BIN = join(repo, "target/ci-release/infinidysk");
/** Where the UI build goes. */
export const UI_DIST = join(repo, "ui/dist");
/** Both are shorter than the `server` fixture's own limit, so this file reports the failure and cleans up. */
const READY_MS = 30_000;
const STOP_MS = 10_000;

export interface Admin {
  username: string;
  password: string;
}

export interface Server {
  /** Where the browser goes: the server answers the UI and the API on one origin. */
  url: string;
  /** Everything the server printed. */
  logPath: string;
  /** Stops the server. Throws when the stop was not clean. */
  stop: () => Promise<void>;
}

export interface Options {
  /** The admin account the server creates at startup. Without it the install is fresh and asks for one. */
  admin?: Admin;
  build?: Build;
  /** The simulated debrid services (debrid.ts). Without them every debrid request fails on a closed loopback port. */
  debrid?: string;
}

const exited = (child: ChildProcess) => child.exitCode !== null || child.signalCode !== null;

// Every server this worker started and has not seen exit. A worker that ends early takes them
// with it. A worker that is killed outright runs no handler, so its servers stay: stop them by hand.
const running = new Set<ChildProcess>();
process.on("exit", () => {
  for (const child of running) child.kill("SIGKILL");
});

/**
 * The server's whole environment. Nothing is inherited but `PATH`, so a developer's own
 * `INFINIDYSK_*` variables (a real database URL, a real config folder) never reach a test.
 * There is no way for a spec to add a variable.
 */
function environment(dir: string, { admin, debrid }: Options): Record<string, string> {
  const env: Record<string, string> = {
    PATH: process.env.PATH ?? "",
    HOME: dir,
    TMPDIR: join(dir, "tmp"),
    NO_COLOR: "1",
    RUST_LOG: "info",
    RUST_BACKTRACE: "1",
    // The browser's zone (playwright.config.ts), so the times the server prints match on every machine.
    TZ: "UTC",
    // The owner of the log folder: this user, not the image's 1000.
    PUID: String(process.getuid?.() ?? 1000),
    PGID: String(process.getgid?.() ?? 1000),
    INFINIDYSK_CONFIG_DIR: join(dir, "config"),
    // Port 0: the system picks a free port and the server logs it.
    INFINIDYSK_LISTEN: "127.0.0.1:0",
    // No FUSE mount, and every folder a setting names is inside `dir`.
    INFINIDYSK__MOUNT__FUSE: "false",
    INFINIDYSK__MOUNT__DIR: join(dir, "mnt"),
    INFINIDYSK__IMPORTS__STRM_DIR: join(dir, "strm"),
    INFINIDYSK__UPDATE__CHECK: "false",
    // The same answer on every machine: media analysis is off.
    INFINIDYSK_FFPROBE: join(dir, "no-ffprobe"),
    INFINIDYSK_DEBRID_SIMULATOR: debrid ?? NO_DEBRID,
  };
  if (admin) {
    env.INFINIDYSK_ADMIN_USERNAME = admin.username;
    env.INFINIDYSK_ADMIN_PASSWORD = admin.password;
  }
  return env;
}

let uiChecked = false;
/** A debug binary reads `ui/dist` from disk. Fails when that build is missing or older than the UI source. */
function checkUiBuild(): void {
  if (uiChecked) return;
  const index = join(UI_DIST, "index.html");
  // Without a build, `cargo build` puts a page there that says so. That page loads no script.
  if (!existsSync(index) || !readFileSync(index, "utf8").includes('src="')) throw new Error('no UI build in ui/dist; run "npm run build" in ui/');
  const sources = ["src", "public"]
    .flatMap((folder) => readdirSync(join(repo, "ui", folder), { recursive: true, withFileTypes: true }))
    .filter((entry) => entry.isFile())
    .map((entry) => statSync(join(entry.parentPath, entry.name)).mtimeMs);
  const inputs = ["index.html", "vite.config.ts", "package-lock.json"].map((file) => statSync(join(repo, "ui", file)).mtimeMs);
  const newest = Math.max(...inputs, ...sources);
  if (newest > statSync(index).mtimeMs) throw new Error('ui/dist is older than the UI source; run "npm run build" in ui/');
  uiChecked = true;
}

/** True when `url` is this test's server: the admin API answers, without a redirect, in the state the test asked for. */
async function answers(url: string, admin?: Admin): Promise<boolean> {
  try {
    const answer = await fetch(`${url}/api/v1/auth`, { redirect: "manual", signal: AbortSignal.timeout(2_000) });
    if (answer.status !== 200) return false;
    const status = (await answer.json()) as { setup_required?: unknown };
    return status.setup_required === !admin;
  } catch {
    return false;
  }
}

/** The server's address once it is ready; `null` when the server exited first. */
async function ready(child: ChildProcess, printed: () => string, logPath: string, admin?: Admin): Promise<string | null> {
  const deadline = Date.now() + READY_MS;
  while (Date.now() < deadline) {
    if (exited(child)) return null;
    // The port comes from this child's own output, so it cannot be another process's port.
    // The white space after the digits: a line that is only half read has no port yet.
    const port = /listening addr=127\.0\.0\.1:(\d+)\s/.exec(printed())?.[1];
    if (port && (await answers(`http://127.0.0.1:${port}`, admin))) return `http://127.0.0.1:${port}`;
    await new Promise((wait) => setTimeout(wait, 50));
  }
  throw new Error(`the server was not ready within ${READY_MS / 1000} s; see ${logPath}`);
}

/** Stops the server. Returns what went wrong; `null` for a clean stop (it was running and exited with code 0). */
function stop(child: ChildProcess): Promise<string | null> {
  return new Promise((done) => {
    if (exited(child)) return done(`the server had already exited (code ${child.exitCode}, signal ${child.signalCode})`);
    let forced = false;
    const kill = setTimeout(() => {
      forced = true;
      child.kill("SIGKILL");
    }, STOP_MS);
    child.once("exit", (code, signal) => {
      clearTimeout(kill);
      if (forced) done(`the server did not stop within ${STOP_MS / 1000} s and was killed`);
      else done(code === 0 ? null : `the server exited with ${signal ? `signal ${signal}` : `code ${code}`}`);
    });
    child.kill("SIGTERM");
  });
}

/** The binary to run for `build`, after the checks that belong to it. */
function binary(dir: string, build: Build): string {
  if (build === "debug") {
    if (!existsSync(DEBUG_BIN)) throw new Error(`no server binary at ${DEBUG_BIN}; run "cargo build --bin infinidysk"`);
    checkUiBuild();
    return DEBUG_BIN;
  }
  if (!existsSync(RELEASE_BIN)) throw new Error(`no server binary at ${RELEASE_BIN}; run "cargo build --profile ci-release -p infinidysk"`);
  const copy = join(dir, "bin/infinidysk");
  mkdirSync(join(dir, "bin"));
  copyFileSync(RELEASE_BIN, copy);
  return copy;
}

/** Starts the server on `dir`, which must be a folder only this test uses. */
export async function startServer(dir: string, options: Options = {}): Promise<Server> {
  mkdirSync(join(dir, "tmp"), { recursive: true });
  const bin = binary(dir, options.build ?? "debug");
  const logPath = join(dir, "server.log");
  const out = createWriteStream(logPath);
  // A log that cannot be written fails the start or the stop of this test; it never ends the worker.
  let logError: Error | null = null;
  out.on("error", (error) => {
    logError ??= error;
  });
  await new Promise<void>((done, fail) => {
    out.once("ready", () => done());
    out.once("error", fail);
  });
  let printed = "";
  const child = spawn(bin, [], { cwd: dir, env: environment(dir, options), stdio: ["ignore", "pipe", "pipe"] });
  running.add(child);
  child.once("exit", () => running.delete(child));
  // `close` comes after the child is gone and its output is read to the end, so the log is whole.
  const ended = new Promise<void>((done) => child.once("close", () => done()));
  const close = async () => {
    await ended;
    if (!out.destroyed) {
      out.end();
      // A failure here is also in `logError`.
      await finished(out).catch(() => {});
    }
    if (logError) throw new Error(`cannot write ${logPath}: ${logError.message}`);
  };
  // A binary that cannot be run reports `error` and never `exit`.
  const started = new Promise<Error | null>((done) => {
    child.once("spawn", () => done(null));
    child.once("error", done);
  });
  // A later `error`, for example a signal that could not be sent, must not end the worker.
  child.on("error", (error) => {
    if (out.writable) out.write(`${error.message}\n`);
  });
  for (const stream of [child.stdout, child.stderr]) {
    stream.on("data", (chunk: Buffer) => {
      // Only the start of the output is searched for the port.
      if (printed.length < 65_536) printed += chunk.toString();
    });
    stream.pipe(out, { end: false });
  }
  const failure = await started;
  if (failure) {
    running.delete(child);
    // The reason the start failed matters more than a log that could not be written.
    await close().catch(() => {});
    throw new Error(`cannot run the server binary: ${failure.message}`);
  }
  let url: string | null;
  try {
    url = await ready(child, () => printed, logPath, options.admin);
  } catch (error) {
    await stop(child);
    await close().catch(() => {});
    throw error;
  }
  if (!url) {
    await close();
    throw new Error(`the server exited during startup:\n${readFileSync(logPath, "utf8").slice(-4000)}`);
  }
  return {
    url,
    logPath,
    stop: async () => {
      const problem = await stop(child);
      await close();
      if (problem) throw new Error(`${problem}; see ${logPath}`);
    },
  };
}
