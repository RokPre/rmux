import type { ExtensionAPI } from "@oh-my-pi/pi-coding-agent";

export default function (omp: ExtensionAPI): void {
	const z = omp.zod;
	omp.registerTool({
		name: "rmux",
		label: "rmux",
		promptSnippet: "Inspect and control local or remote rmux sessions",
		description: `Run the real rmux executable with literal argv; no shell is used. Use command ls, new, attach, kill, or ctl. All except ls require an explicit session (SESSION or HOST:SESSION); for ls, args may contain a host. args are the remaining rmux CLI arguments, one string per argument. Inspect status to discover session-local IDs; omitted --window uses the session's shared focused window.

Examples:
- Detached session: {"command":"new","session":"work","args":["--detached"]}
- Status: {"command":"ctl","session":"omp-rmux","args":["status","--json"]}
- Hidden named buffer: {"command":"ctl","session":"omp-rmux","args":["new-buffer","--name","logs","--hidden"]}
- Split window 1 showing buffer 2: {"command":"ctl","session":"omp-rmux","args":["split-vertical","--window","1","--buffer","2"]}
- Focus window 1: {"command":"ctl","session":"omp-rmux","args":["focus-window","--window","1"]}

Use new with --detached to create a session without a terminal, locally or remotely. Without --detached, new and attach require an interactive terminal, which this tool does not provide. If a creation error says the session may exist, check ls on the target host before retrying. kill forcibly terminates the session and its processes; close-buffer forcibly stops programs and closing the last buffer ends the session. Use destructive actions only when authorized. close-window removes views without stopping buffers. If a control reply is lost, the outcome may be unknown: inspect status before retrying. See rmux --help or the rmux guide for all arguments.`,
		parameters: z.object({
			command: z.string().describe("One of ls, new, attach, kill, ctl"),
			session: z.string().describe("Explicit local SESSION or remote HOST:SESSION; omit for ls").optional(),
			args: z.array(z.string()).describe("Remaining CLI arguments as separate literal strings").optional(),
		}),
		async execute(_id, { command, session, args = [] }, signal, _onUpdate, ctx) {
			if (!["ls", "new", "attach", "kill", "ctl"].includes(command)) {
				throw new Error(`Unsupported rmux command: ${command}`);
			}
			if (command !== "ls" && !session) {
				throw new Error(`${command} requires an explicit session`);
			}
			if (command === "ls" && session !== undefined) {
				throw new Error("ls takes an optional host in args, not a session");
			}
			const argv = command === "ls" ? [command, ...args] : [command, session!, ...args];
			const result = await omp.exec("rmux", argv, { cwd: ctx.cwd, signal });
			if (result.code !== 0 || result.killed) {
				throw new Error(`rmux exited with code ${result.code}${result.killed ? " (killed)" : ""}\nstdout:\n${result.stdout}\nstderr:\n${result.stderr}`);
			}
			return {
				content: [{ type: "text", text: `stdout:\n${result.stdout}\nstderr:\n${result.stderr}` }],
				details: { code: result.code },
			};
		},
	});
}
