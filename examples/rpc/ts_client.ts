#!/usr/bin/env bun
/**
 * Minimal zero-dependency TypeScript client for `bp --rpc` (works with Bun or Node 22+).
 *
 * Usage:
 *   bun examples/rpc/ts_client.ts "summarize this repository" --cwd .
 */

import { spawn } from "node:child_process";
import { createInterface } from "node:readline";

const [prompt, ...extraArgs] = process.argv.slice(2);
if (!prompt) {
  console.error("usage: ts_client.ts <prompt> [extra bp flags...]");
  process.exit(2);
}

const proc = spawn("bp", ["--rpc", ...extraArgs], {
  stdio: ["pipe", "pipe", "inherit"],
});

const send = (cmd: Record<string, unknown>) => {
  proc.stdin.write(`${JSON.stringify(cmd)}\n`);
};

const rl = createInterface({ input: proc.stdout });
let sentPrompt = false;
let taskCode = 1;
const exit = new Promise<number>((resolve) => proc.on("close", (code) => resolve(code ?? 1)));

for await (const line of rl) {
  if (!line.trim()) continue;
  const ev = JSON.parse(line);

  if (ev.type === "session_info") {
    console.error(`[session ${ev.session_id}]`);
    if (!sentPrompt) {
      sentPrompt = true;
      send({ id: 1, type: "prompt", message: prompt });
    }
    continue;
  }

  if (ev.type === "message_update" && ev.delta?.kind === "text") {
    process.stdout.write(ev.delta.text);
  } else if (ev.type === "tool_execution_start") {
    console.error(`\n[tool] ${ev.name}`);
  } else if (ev.type === "question") {
    const answers = (ev.questions ?? []).map((q: { options?: { label: string }[] }) =>
      q.options?.[0]?.label ? [q.options[0].label] : ["continue"],
    );
    send({ id: 2, type: "answer", question_id: ev.id, answers });
  } else if (ev.type === "run_result") {
    taskCode = ev.exit_code;
    console.error(`\n[${ev.status}] ${ev.reason}`);
  } else if (ev.type === "response" && !ev.success) {
    console.error(`\n[request failed] ${ev.error}`);
    if (ev.id === 1) break;
  } else if (ev.type === "state" && ev.message === "settled") {
    process.stdout.write("\n");
    break;
  } else if (ev.type === "error") {
    console.error(`\n[error] ${ev.message}`);
  }
}

proc.stdin.end();
process.exit((await exit) || taskCode);
