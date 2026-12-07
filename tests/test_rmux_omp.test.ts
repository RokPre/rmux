import { afterAll, beforeAll, expect, test } from "bun:test";
import { execFile } from "node:child_process";
import { chmod, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { promisify } from "node:util";
import type { ExtensionAPI } from "@oh-my-pi/pi-coding-agent";

import register from "../contrib/rmux-omp.ts";
const execFileAsync = promisify(execFile);
let dir: string;
let tool: { execute: (id: string, params: object, signal: undefined, update: undefined, ctx: { cwd: string }) => Promise<{ content: { text: string }[] }> };
let path: string;

beforeAll(async () => {
	dir = await mkdtemp(join(tmpdir(), "rmux-omp-test-"));
	path = `${dir}:${process.env.PATH}`;
	await writeFile(join(dir, "rmux"), `#!/usr/bin/node
if (process.argv[2] === "kill") {
  process.stdout.write("partial output\\n");
  process.stderr.write("rmux failure\\n");
  process.exit(23);
}
process.stdout.write(JSON.stringify(process.argv.slice(2)));
`);
	await chmod(join(dir, "rmux"), 0o755);
	register({
		zod: {
			string: () => ({ describe: () => ({ optional: () => ({}) }) }),
			array: () => ({ describe: () => ({ optional: () => ({}) }) }),
			object: () => ({}),
		},
		registerTool(definition: typeof tool) { tool = definition; },
		async exec(command: string, args: string[], options: { cwd: string; signal?: AbortSignal }) {
			try {
				const result = await execFileAsync(command, args, { ...options, env: { ...process.env, PATH: path } });
				return { ...result, code: 0, killed: false };
			} catch (error: unknown) {
				if (!(error instanceof Error) || !("code" in error) || typeof error.code !== "number" ||
					!("stdout" in error) || !("stderr" in error) || !("killed" in error)) throw error;
				return { stdout: error.stdout, stderr: error.stderr, code: error.code, killed: error.killed };
			}
		},
	} as unknown as ExtensionAPI); // The test supplies only the API methods used by this extension.
});

afterAll(async () => { await rm(dir, { recursive: true, force: true }); });

async function run(params: object) {
	return tool.execute("test", params, undefined, undefined, { cwd: dir });
}

test("passes literal arguments to the executable without shell interpretation", async () => {
	const args = ["new-buffer", "--name", "a b; $(touch not-created)", "--hidden", "--", "printf", "", "x y", "*", "--name=--buffer"];
	const result = await run({ command: "ctl", session: "user@host:omp-rmux", args });
	expect(result.content[0].text).toBe(`stdout:\n${JSON.stringify(["ctl", "user@host:omp-rmux", ...args])}\nstderr:\n`);
	expect(await Bun.file(join(dir, "not-created")).exists()).toBe(false);
});

test("passes list host and control operations unchanged", async () => {
	for (const [command, session, args] of [
		["ls", undefined, ["remote"]],
		["ctl", "omp-rmux", ["status", "--json"]],
		["ctl", "omp-rmux", ["split-vertical", "--window", "1", "--buffer", "2"]],
		["ctl", "omp-rmux", ["focus-window", "--window", "1"]],
		["ctl", "omp-rmux", ["close-buffer", "--name=--buffer"]],
		["new", "work", ["--cwd", "a b", "--", "prog", "x y"]],
		["attach", "work", []],
	] as const) {
		const result = await run({ command, session, args });
		const argv = session === undefined ? [command, ...args] : [command, session, ...args];
		expect(result.content[0].text).toBe(`stdout:\n${JSON.stringify(argv)}\nstderr:\n`);
	}
});

test("rejects missing session rather than guessing", async () => {
	for (const command of ["new", "attach", "kill", "ctl"]) {
		await expect(run({ command })).rejects.toThrow("requires an explicit session");
	}
});

test("rejects removed up command", async () => {
	await expect(run({ command: "up", session: "work" })).rejects.toThrow("Unsupported rmux command: up");
});

test("propagates nonzero exit, stdout and stderr as a tool error", async () => {
	await expect(run({ command: "kill", session: "work" })).rejects.toThrow("rmux exited with code 23\nstdout:\npartial output\n\nstderr:\nrmux failure\n");
});

test("propagates real rmux errors", async () => {
	path = process.env.PATH!;
	try {
		await expect(run({ command: "ctl", session: "missing", args: ["not-an-action"] })).rejects.toThrow("rmux: ctl requires a supported action");
	} finally {
		path = `${dir}:${process.env.PATH}`;
	}
});
