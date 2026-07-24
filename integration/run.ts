import { spawn, type ChildProcess } from "node:child_process";
import { existsSync, mkdtempSync, rmSync } from "node:fs";
import net from "node:net";
import { tmpdir } from "node:os";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const integrationDir = dirname(fileURLToPath(import.meta.url));
const repoRoot = resolve(integrationDir, "..");
const binary = resolve(repoRoot, "target", "movelite");
// The files share one server and one mutable session, so each captures its own
// "before" state and uses its own accounts. Order matters only in that a file
// must not assume a version the previous one did not leave behind.
const testFiles = process.env.MOVELITE_BENCH
  ? ["benchmark.ts"]
  : ["integration.ts", "trace-commit.ts", "concurrency.ts"];

async function getFreePort(): Promise<number> {
  return new Promise((resolvePort, reject) => {
    const server = net.createServer();
    server.on("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const address = server.address();
      if (!address || typeof address === "string") {
        server.close(() => reject(new Error("failed to allocate a test port")));
        return;
      }
      server.close(() => resolvePort(address.port));
    });
  });
}

async function waitForReady(url: string): Promise<void> {
  const deadline = Date.now() + 30_000;
  while (Date.now() < deadline) {
    try {
      if ((await fetch(`${url}/v1/`)).ok) return;
    } catch {
      // The process is still starting.
    }
    await new Promise((resolveWait) => setTimeout(resolveWait, 250));
  }
  throw new Error(`movelite did not become ready at ${url}`);
}

async function runTest(file: string, env: NodeJS.ProcessEnv): Promise<void> {
  const tsx = resolve(integrationDir, "node_modules", "tsx", "dist", "cli.mjs");
  const child = spawn(process.execPath, [tsx, file], {
    cwd: integrationDir,
    env,
    stdio: "inherit",
  });
  const exitCode = await new Promise<number>((resolveCode, reject) => {
    child.on("error", reject);
    child.on("exit", (code) => resolveCode(code ?? 1));
  });
  if (exitCode !== 0) throw new Error(`${file} exited with code ${exitCode}`);
}

function stop(child: ChildProcess): Promise<void> {
  return new Promise((resolveStop) => {
    if (child.exitCode !== null || child.signalCode !== null) {
      resolveStop();
      return;
    }
    child.once("exit", () => resolveStop());
    child.kill("SIGTERM");
    setTimeout(() => {
      if (child.exitCode === null && child.signalCode === null) child.kill("SIGKILL");
    }, 2_000).unref();
  });
}

async function main(): Promise<void> {
  if (!existsSync(binary)) {
    throw new Error(`missing ${binary}; run ./build.sh before npm test`);
  }

  const port = await getFreePort();
  const token = "integration-test-token";
  const sessionDir = mkdtempSync(resolve(tmpdir(), "movelite-integration-"));
  const url = `http://127.0.0.1:${port}`;
  const server = spawn(
    binary,
    [
      "start",
      "--port",
      String(port),
      "--auth-token",
      token,
      "--session-dir",
      sessionDir,
      "--reset",
    ],
    { cwd: repoRoot, stdio: ["ignore", "inherit", "inherit"] },
  );

  try {
    await waitForReady(url);
    const env = {
      ...process.env,
      MOVELITE_URL: url,
      MOVELITE_TOKEN: token,
      MOVELITE_SESSION_DIR: sessionDir,
    };
    for (const file of testFiles) await runTest(file, env);
  } finally {
    await stop(server);
    rmSync(sessionDir, { recursive: true, force: true });
  }
}

main().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});
