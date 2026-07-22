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

function percentile(values: number[], fraction: number): number {
  const sorted = [...values].sort((a, b) => a - b);
  return sorted[Math.min(sorted.length - 1, Math.floor(sorted.length * fraction))];
}

async function measure(name: string, operation: () => Promise<unknown>): Promise<void> {
  for (let i = 0; i < 3; i++) await operation();
  const samples: number[] = [];
  for (let i = 0; i < 20; i++) {
    const start = performance.now();
    await operation();
    samples.push(performance.now() - start);
  }
  console.log(JSON.stringify({
    endpoint: name,
    samples: samples.length,
    p50_ms: Number(percentile(samples, 0.50).toFixed(2)),
    p95_ms: Number(percentile(samples, 0.95).toFixed(2)),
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

  await measure("simulate", () => aptos.transaction.simulate.simple({
    signerPublicKey: signer.publicKey,
    transaction,
  }));
  await measure("trace_dry", async () => {
    const response = await fetch(`${url}/v1/transactions/trace`, {
      method: "POST",
      headers: { "content-type": "application/x.aptos.signed_transaction+bcs" },
      body: signedBody,
    });
    assert.equal(response.status, 200);
    await response.arrayBuffer();
  });
}

main().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});
