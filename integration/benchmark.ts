import assert from "node:assert/strict";
import {
  Account,
  Aptos,
  AptosConfig,
  Ed25519PrivateKey,
  generateSignedTransaction,
  Network,
} from "@aptos-labs/ts-sdk";

const url = process.env.MOVELITE_URL;
const token = process.env.MOVELITE_TOKEN;
assert(url && token);

const aptos = new Aptos(
  new AptosConfig({ network: Network.CUSTOM, fullnode: `${url}/v1` }),
);
const signer = Account.fromPrivateKey({
  privateKey: new Ed25519PrivateKey(`0x${"3".padStart(64, "0")}`),
});

const WARMUP = 10;
const SAMPLES = 200;

/// Nearest-rank percentile. `Math.floor(n * fraction)` is off by one at the
/// top: with n=20 it selects index 19, so the reported "p95" was just the
/// slowest sample. SAMPLES is high enough for the 95th to mean something.
function percentile(sorted: number[], fraction: number): number {
  const rank = Math.ceil(fraction * sorted.length);
  return sorted[Math.min(sorted.length - 1, Math.max(0, rank - 1))];
}

async function measure(name: string, operation: () => Promise<unknown>): Promise<void> {
  for (let i = 0; i < WARMUP; i++) await operation();
  const samples: number[] = [];
  for (let i = 0; i < SAMPLES; i++) {
    const start = performance.now();
    await operation();
    samples.push(performance.now() - start);
  }
  samples.sort((a, b) => a - b);
  const round = (value: number) => Number(value.toFixed(2));
  console.log(JSON.stringify({
    endpoint: name,
    samples: samples.length,
    min_ms: round(samples[0]),
    p50_ms: round(percentile(samples, 0.5)),
    p95_ms: round(percentile(samples, 0.95)),
    max_ms: round(samples[samples.length - 1]),
  }));
}

async function main(): Promise<void> {
  const funded = await fetch(
    `${url}/mint?address=${signer.accountAddress}&amount=10000000000`,
    { method: "POST", headers: { "x-movelite-token": token } },
  );
  assert.equal(funded.status, 200);

  const transaction = await aptos.transaction.build.simple({
    sender: signer.accountAddress,
    data: {
      function: "0x1::aptos_account::transfer",
      typeArguments: [],
      functionArguments: [`0x${"44".padStart(64, "0")}`, 1],
    },
  });
  const signedBody = generateSignedTransaction({
    transaction,
    senderAuthenticator: aptos.transaction.sign({ signer, transaction }),
  });

  // Assert success inside the measured operation: a regression that made
  // simulation fail would still return 200 and would benchmark *faster*,
  // so a functional break would read as a performance win.
  await measure("simulate", async () => {
    const [simulation] = await aptos.transaction.simulate.simple({
      signerPublicKey: signer.publicKey,
      transaction,
    });
    assert.equal(simulation.success, true, simulation.vm_status);
  });
  await measure("trace_dry", async () => {
    const response = await fetch(`${url}/v1/transactions/trace`, {
      method: "POST",
      headers: { "content-type": "application/x.aptos.signed_transaction+bcs" },
      body: signedBody,
    });
    assert.equal(response.status, 200);
    const trace = await response.json() as { success: boolean; vm_status: string };
    assert.equal(trace.success, true, trace.vm_status);
  });
}

main().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});
