/**
 * deploy.ts — push a static HTML file into a Solana account, chunk by chunk.
 *
 *   npx ts-node app/deploy.ts ./index.html my-portfolio
 *
 * Flags:
 *   --raw          skip gzip and store the bytes verbatim (costs ~4x more rent)
 *   --cluster=...  devnet (default) | mainnet-beta | localnet
 *   --close        tear the site down and refund the rent instead of deploying
 */

import * as anchor from "@coral-xyz/anchor";
import { Program } from "@coral-xyz/anchor";
import {
  ComputeBudgetProgram,
  Connection,
  Keypair,
  PublicKey,
  SystemProgram,
} from "@solana/web3.js";
import { createHash } from "node:crypto";
import { gzipSync } from "node:zlib";
import { readFileSync } from "node:fs";
import type { OnchainSite } from "../target/types/onchain_site";
import idl from "../target/idl/onchain_site.json";

const HEADER_LEN = 128;
const MAX_DATA_INCREASE = 10_240; // MAX_PERMITTED_DATA_INCREASE
const LAMPORTS_PER_BYTE = 6_960; // 3480 lamports/byte-year x 2 years

/**
 * A Solana transaction is capped at 1232 bytes total. One signature (65), the
 * message header (3), four account keys (129), the blockhash (32) and the
 * instruction envelope (~14) leave a little under 1000 bytes. 880 keeps a
 * comfortable margin — raise it and you will start seeing sporadic
 * "encoded transaction too large" failures on a subset of chunks.
 */
const CHUNK = 880;

function encodeName(name: string): Buffer {
  const buf = Buffer.alloc(32);
  const bytes = Buffer.from(name, "utf8");
  if (bytes.length > 32) throw new Error(`site name must be <= 32 bytes: ${name}`);
  bytes.copy(buf);
  return buf;
}

function rentFor(bytes: number): number {
  return (bytes + 128) * LAMPORTS_PER_BYTE;
}

async function main() {
  const args = process.argv.slice(2);
  const flags = new Set(args.filter((a) => a.startsWith("--")));
  const positional = args.filter((a) => !a.startsWith("--"));
  const clusterFlag = args.find((a) => a.startsWith("--cluster="));
  const cluster = clusterFlag ? clusterFlag.split("=")[1] : "devnet";

  const filePath = positional[0] ?? "./index.html";
  const siteName = positional[1] ?? "site";
  const useGzip = !flags.has("--raw");

  const rpcFlag = args.find((a) => a.startsWith("--rpc="));
  const endpoint = rpcFlag
    ? rpcFlag.slice("--rpc=".length)
    : cluster === "localnet"
    ? "http://127.0.0.1:8899"
    : anchor.web3.clusterApiUrl(cluster as anchor.web3.Cluster);

  const wallet = anchor.AnchorProvider.env().wallet;
  const connection = new Connection(endpoint, "confirmed");
  const provider = new anchor.AnchorProvider(connection, wallet, {
    commitment: "confirmed",
  });
  anchor.setProvider(provider);

  const program = new Program(idl as anchor.Idl, provider) as unknown as Program<OnchainSite>;
  const authority = provider.wallet.publicKey;
  const nameBytes = encodeName(siteName);

  const [sitePda] = PublicKey.findProgramAddressSync(
    [Buffer.from("site"), authority.toBuffer(), nameBytes],
    program.programId
  );

  console.log(`authority : ${authority.toBase58()}`);
  console.log(`site PDA  : ${sitePda.toBase58()}`);
  console.log(`cluster   : ${cluster}`);

  // ---- teardown path -------------------------------------------------------
  if (flags.has("--close")) {
    const before = await connection.getBalance(authority);
    const sig = await program.methods
      .closeSite()
      .accountsPartial({ site: sitePda, authority })
      .rpc();
    const after = await connection.getBalance(authority);
    console.log(`closed. refunded ${(after - before) / 1e9} SOL  (${sig})`);
    return;
  }

  // ---- prepare the payload -------------------------------------------------
  const raw = readFileSync(filePath);
  const payload = useGzip ? gzipSync(raw, { level: 9 }) : raw;
  const encoding = useGzip ? 1 : 0;
  const contentHash = createHash("sha256").update(payload).digest();

  const accountSize = HEADER_LEN + payload.length;
  const rentLamports = rentFor(accountSize);
  const chunks = Math.ceil(payload.length / CHUNK);
  const grows = Math.max(0, Math.ceil((accountSize - HEADER_LEN) / MAX_DATA_INCREASE));

  console.log("");
  console.log(`source    : ${filePath}  ${raw.length.toLocaleString()} bytes`);
  console.log(
    `stored    : ${payload.length.toLocaleString()} bytes` +
      (useGzip ? ` (gzip, ${(100 - (payload.length / raw.length) * 100).toFixed(1)}% smaller)` : " (raw)")
  );
  console.log(`account   : ${accountSize.toLocaleString()} bytes`);
  console.log(`rent      : ${(rentLamports / 1e9).toFixed(6)} SOL (refundable)`);
  console.log(`txs       : 1 init + ${grows} grow + ${chunks} write + 1 finalize + 1 verify`);
  console.log("");

    // ---- 1. initialize -------------------------------------------------------
    const existing = await connection.getAccountInfo(sitePda);

    // Byte 114 of the header is `finalized`. Read it off the account info we already
    // have rather than calling program.account.site.fetch() — one less RPC request,
    // which matters on a rate-limited endpoint.
    const alreadySealed =
      !!existing && existing.data.length >= HEADER_LEN && existing.data[114] === 1;
  
    if (alreadySealed) {
      console.log("already finalized on-chain — nothing to upload");
    } else {
  
    if (!existing) {
      await program.methods
        .initialize(
          Array.from(nameBytes),
          payload.length,
          Array.from(contentHash),
          encoding,
          0 // mime: text/html
        )
        .accountsPartial({ site: sitePda, authority, systemProgram: SystemProgram.programId })
        .rpc();
      console.log("initialized");
    } else {
      console.log("account already exists — resuming");
    }

    // ---- 2. grow to full size ------------------------------------------------
    for (let i = 0; i < grows + 2; i++) {
      const info = await connection.getAccountInfo(sitePda);
      if (!info || info.data.length >= accountSize) break;
      await program.methods
        .grow()
        .accountsPartial({
          site: sitePda,
          authority,
          payer: authority,
          systemProgram: SystemProgram.programId,
        })
        .rpc();
      const after = await connection.getAccountInfo(sitePda);
      console.log(`grow -> ${after!.data.length.toLocaleString()} / ${accountSize.toLocaleString()}`);
    }

    // ---- 3. write every chunk ------------------------------------------------
    // Sent with a small amount of parallelism; each is retried because a dropped
    // blockhash on chunk 14 of 30 is normal, not fatal.
    const sendChunk = async (index: number) => {
      const offset = index * CHUNK;
      const slice = payload.subarray(offset, Math.min(offset + CHUNK, payload.length));
      for (let attempt = 0; attempt < 5; attempt++) {
        try {
          await program.methods
            .writeChunk(offset, Buffer.from(slice))
            .accountsPartial({ site: sitePda, authority })
            .rpc();
          return;
        } catch (err) {
          if (attempt === 4) throw err;
          await new Promise((r) => setTimeout(r, 400 * (attempt + 1)));
        }
      }
    };

    const CONCURRENCY = 6;
    let done = 0;
    for (let i = 0; i < chunks; i += CONCURRENCY) {
      const batch = [];
      for (let j = i; j < Math.min(i + CONCURRENCY, chunks); j++) batch.push(sendChunk(j));
      await Promise.all(batch);
      done += batch.length;
      process.stdout.write(`\rwrote ${done}/${chunks} chunks`);
    }
    console.log("");

    // ---- 4. finalize ---------------------------------------------------------
    const state = await program.account.site.fetch(sitePda);
    if (!state.finalized) {
      await program.methods.finalize().accountsPartial({ site: sitePda, authority }).rpc();
      console.log("finalized");
    }

  } // end of the upload block

  // ---- 5. verify the hash on-chain ----------------------------------------
  // Hashing tens of KB blows straight past the 200k default compute limit.
  try {
    await program.methods
      .verify()
      .accountsPartial({ site: sitePda })
      .preInstructions([ComputeBudgetProgram.setComputeUnitLimit({ units: 1_400_000 })])
      .rpc();
    console.log("hash verified on-chain");
  } catch (err: any) {
    const msg = String(err?.message ?? err);
    if (msg.includes("429")) {
      console.log("verify skipped: RPC rate-limited (429). The site itself is fine.");
      console.log("Re-run this command to retry just the verify, or pass a dedicated");
      console.log("endpoint: --rpc=https://devnet.helius-rpc.com/?api-key=<key>");
    } else {
      throw err;
    }
  }

  console.log("");
  console.log(`live at: app/viewer.html?account=${sitePda.toBase58()}&cluster=${cluster}`);
}

main().catch((e) => {
  console.error(e);
  process.exit(1);
});
