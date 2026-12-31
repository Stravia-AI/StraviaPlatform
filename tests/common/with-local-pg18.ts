import { spawn, type ChildProcess } from "node:child_process";
import { constants } from "node:os";
import { watchInterrupts, withLocalPg18, type Interrupt } from "./local-pg18";

const [command, ...args] = process.argv.slice(2);
if (!command)
  throw new Error("Usage: bun with-local-pg18.ts COMMAND [ARGS...]");
let child: ChildProcess | undefined;
let interrupted: Interrupt | undefined;
const unwatch = watchInterrupts((signal) => {
  interrupted ??= signal;
  child?.kill(signal);
});
try {
  process.exitCode = await withLocalPg18(async (env) => {
    if (interrupted) return 128 + constants.signals[interrupted];
    return new Promise<number>((resolve, reject) => {
      child = spawn(command, args, { env, stdio: "inherit" });
      child.once("error", reject);
      child.once("close", (code, signal) =>
        resolve(code ?? (signal ? 128 + constants.signals[signal] : 1)),
      );
    });
  });
} finally {
  const signal = unwatch();
  if (signal) process.exitCode = 128 + constants.signals[signal];
}
