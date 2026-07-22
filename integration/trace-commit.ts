import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import {
  Account,
  Aptos,
  AptosConfig,
  Ed25519PrivateKey,
  generateSignedTransaction,
  Network,
  type SimpleTransaction,
} from "@aptos-labs/ts-sdk";

const url = process.env.MOVELITE_URL;
const token = process.env.MOVELITE_TOKEN;
const sessionDir = process.env.MOVELITE_SESSION_DIR;
assert(url, "MOVELITE_URL is required");
assert(token, "MOVELITE_TOKEN is required");
assert(sessionDir, "MOVELITE_SESSION_DIR is required");

const aptos = new Aptos(
  new AptosConfig({ network: Network.CUSTOM, fullnode: `${url}/v1` }),
);
const signer = Account.fromPrivateKey({
  privateKey: new Ed25519PrivateKey(`0x${"2".padStart(64, "0")}`),
});
const recipient = `0x${"43".padStart(64, "0")}`;
const amount = 321;

async function buildTransfer(): Promise<SimpleTransaction> {
  return aptos.transaction.build.simple({
    sender: signer.accountAddress,
    data: {
      function: "0x1::aptos_account::transfer",
      typeArguments: [],
      functionArguments: [recipient, amount],
    },
  });
}

async function trace(transaction: SimpleTransaction, query = ""): Promise<Response> {
  const body = generateSignedTransaction({
    transaction,
    senderAuthenticator: aptos.transaction.sign({ signer, transaction }),
  });
  return fetch(`${url}/v1/transactions/trace${query}`, {
    method: "POST",
    headers: { "content-type": "application/x.aptos.signed_transaction+bcs" },
    body,
  });
}

async function ledgerVersion(): Promise<bigint> {
  const response = await fetch(`${url}/v1/`);
  assert.equal(response.status, 200);
  return BigInt((await response.json() as Record<string, string>).ledger_version);
}

function persistedState(): string {
  return ["config.json", "delta.json"]
    .map((name) => readFileSync(resolve(sessionDir, name), "utf8"))
    .join("\n");
}

async function main(): Promise<void> {
  const funded = await fetch(
    `${url}/mint?address=${signer.accountAddress}&amount=10000000000`,
    { method: "POST", headers: { "x-movelite-token": token } },
  );
  assert.equal(funded.status, 200);
  const recipientFunded = await fetch(`${url}/mint?address=${recipient}&amount=1`, {
    method: "POST",
    headers: { "x-movelite-token": token },
  });
  assert.equal(recipientFunded.status, 200);

  const sequenceBefore = (await aptos.getAccountInfo({
    accountAddress: signer.accountAddress,
  })).sequence_number;
  const ledgerBefore = await ledgerVersion();
  const filesBefore = persistedState();

  const dryResponse = await trace(await buildTransfer());
  assert.equal(dryResponse.status, 200);
  const dry = await dryResponse.json() as Record<string, any>;
  assert.equal(dry.success, true, dry.vm_status);
  assert.equal(typeof dry.txn_hash, "string");
  assert.equal(typeof dry.root, "object");
  assert.equal(
    (await aptos.getAccountInfo({ accountAddress: signer.accountAddress })).sequence_number,
    sequenceBefore,
  );
  assert.equal(await ledgerVersion(), ledgerBefore);
  assert.equal(persistedState(), filesBefore, "dry trace must not write session files");
  console.log("PASS: dry trace returns a tree without mutating state");

  // Default auth intentionally permits Aptos-compatible mutation endpoints;
  // only /mint is gated unless the server starts with --strict-local-auth.
  const commitResponse = await trace(await buildTransfer(), "?commit=true");
  assert.equal(commitResponse.status, 200);
  const committed = await commitResponse.json() as Record<string, any>;
  assert.equal(committed.success, true, committed.vm_status);
  assert.equal(
    BigInt((await aptos.getAccountInfo({ accountAddress: signer.accountAddress })).sequence_number),
    BigInt(sequenceBefore) + 1n,
  );
  assert.equal(await ledgerVersion(), ledgerBefore + 1n);

  const byHash = await fetch(`${url}/v1/transactions/by_hash/${committed.txn_hash}`);
  assert.equal(byHash.status, 200);
  const record = await byHash.json() as Record<string, unknown>;
  assert.equal(record.hash, committed.txn_hash);
  assert.equal(record.success, true);
  console.log("PASS: trace commit mutates exactly once and stores the transaction by hash");
}

main().catch((error) => {
  console.error(error);
  process.exitCode = 1;
});
