// Offline check of the Claude route: one long-lived Claude Code process serves a whole thread while
// the harness runs the tools. Tools travel over Claude Code's own stdio control channel (an "sdk"
// MCP server), so there is no HTTP server, port or temp file.
//
// Nothing here reaches Anthropic. The sign-in is a fake file in a throwaway HOME, the upstream is a
// loopback fixture named by ANTHROPIC_BASE_URL, and HTTPS_PROXY points at a dead port.
//
// Usage:
//   CLAUDE_BIN=/path/to/claude node claude-persistent.mjs [mode ...]      (no mode: run every check)
//   The mode "memory" only prints measurements and runs when named.
// CLAUDE_BIN must be the real binary, not a wrapper script.
// Each mode prints its checks and the process exits 1 if any check fails.
// Request bodies land in $SPIKE_OUT when it is set.
import { spawn } from "node:child_process";
import { mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";

const CLAUDE = process.env.CLAUDE_BIN;
if (!CLAUDE) throw new Error("Set CLAUDE_BIN to the Claude Code binary");
const OUT = process.env.SPIKE_OUT;
if (OUT) mkdirSync(OUT, { recursive: true });
const VERBOSE = process.env.SPIKE_VERBOSE === "1";
// Extra flags and variables for experiments, for example SPIKE_EXTRA_ARGS="--bare".
const EXTRA_ARGS = process.env.SPIKE_EXTRA_ARGS ? process.env.SPIKE_EXTRA_ARGS.split(" ") : [];
const EXTRA_ENV = process.env.SPIKE_EXTRA_ENV ? JSON.parse(process.env.SPIKE_EXTRA_ENV) : {};

const started = Date.now();
const now = () => (Date.now() - started) / 1000;
const log = (...parts) => console.log(`[${now().toFixed(2)}s]`, ...parts);
const trace = (...parts) => VERBOSE && log(...parts);
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

let failures = 0;
function check(name, ok, detail = "") {
	if (!ok) failures++;
	console.log(`  ${ok ? "ok  " : "FAIL"} ${name}${detail ? `  (${detail})` : ""}`);
}

// --- Fake Anthropic upstream ----------------------------------------------------------------
// The answer depends on the newest user message. A tool_result gets a text answer. RUN_TOOL gets 2
// calls of `bash`, READ_TWICE gets 2 calls of `read`, SLOW gets an answer that takes 3 s.
const requests = [];
function answer(res, blocks, stopReason, slowMs = 0) {
	const sse = (type, data) => res.write(`event: ${type}\ndata: ${JSON.stringify({ type, ...data })}\n\n`);
	res.writeHead(200, { "content-type": "text/event-stream" });
	sse("message_start", {
		message: {
			id: `msg_${requests.length}`,
			type: "message",
			role: "assistant",
			model: "claude-sonnet-5-5",
			content: [],
			stop_reason: null,
			usage: { input_tokens: 10, output_tokens: 1, cache_read_input_tokens: 0, cache_creation_input_tokens: 0 },
		},
	});
	blocks.forEach((block, index) => {
		if (block.type === "text") {
			sse("content_block_start", { index, content_block: { type: "text", text: "" } });
			sse("content_block_delta", { index, delta: { type: "text_delta", text: block.text } });
		} else {
			sse("content_block_start", { index, content_block: { type: "tool_use", id: block.id, name: block.name, input: {} } });
			sse("content_block_delta", { index, delta: { type: "input_json_delta", partial_json: JSON.stringify(block.input) } });
		}
		sse("content_block_stop", { index });
	});
	const finish = () => {
		sse("message_delta", { delta: { stop_reason: stopReason }, usage: { output_tokens: 5 } });
		sse("message_stop", {});
		res.end();
	};
	if (slowMs) setTimeout(finish, slowMs);
	else finish();
}

const textOf = (message) =>
	typeof message.content === "string"
		? message.content
		: message.content.map((block) => (typeof block.text === "string" ? block.text : JSON.stringify(block))).join("\n");

const upstream = createServer((req, res) => {
	const chunks = [];
	req.on("data", (chunk) => chunks.push(chunk));
	req.on("end", () => {
		const body = Buffer.concat(chunks).toString("utf8");
		if (req.method !== "POST" || !req.url.startsWith("/v1/messages") || req.url.includes("count_tokens"))
			return res.writeHead(200, { "content-type": "application/json" }).end("{}");
		const parsed = JSON.parse(body);
		requests.push(parsed);
		const n = requests.length;
		if (OUT) writeFileSync(join(OUT, `request-${n}.json`), body);
		trace(`upstream request ${n}: model=${parsed.model} effort=${parsed.output_config?.effort} messages=${parsed.messages.length}`);
		const lastUser = parsed.messages.findLast((message) => message.role === "user");
		const text = textOf(lastUser);
		const hasToolResult = Array.isArray(lastUser.content) && lastUser.content.some((block) => block.type === "tool_result");
		const twoCalls = (tool) => [
			{ type: "text", text: "calling tools" },
			{ type: "tool_use", id: `toolu_${n}a`, name: `mcp__cielr__${tool}`, input: { arg: "one" } },
			{ type: "tool_use", id: `toolu_${n}b`, name: `mcp__cielr__${tool}`, input: { arg: "two" } },
		];
		// SEARCH_TOOL: first ask Claude Code's tool search for a deferred tool, then call that tool.
		const lastAssistant = parsed.messages.findLast((message) => message.role === "assistant");
		const lastCalls = Array.isArray(lastAssistant?.content) ? lastAssistant.content.filter((block) => block.type === "tool_use").map((block) => block.name) : [];
		if (hasToolResult && lastCalls.includes("ToolSearch"))
			return answer(res, [{ type: "tool_use", id: `toolu_${n}c`, name: "mcp__cielr__ciel_tool_7", input: { arg: "found" } }], "tool_use");
		if (!hasToolResult && text.includes("SEARCH_TOOL"))
			return answer(res, [{ type: "tool_use", id: `toolu_${n}s`, name: "ToolSearch", input: { query: "select:mcp__cielr__ciel_tool_7", max_results: 5 } }], "tool_use");
		if (hasToolResult) return answer(res, [{ type: "text", text: `saw tool result (request ${n})` }], "end_turn");
		if (text.includes("RUN_TOOL")) return answer(res, twoCalls("bash"), "tool_use");
		if (text.includes("READ_TWICE")) return answer(res, twoCalls("read"), "tool_use");
		if (text.includes("SLOW")) return answer(res, [{ type: "text", text: "slow answer" }], "end_turn", 3000);
		return answer(res, [{ type: "text", text: `plain answer (request ${n})` }], "end_turn");
	});
});
await new Promise((resolve) => upstream.listen(0, "127.0.0.1", resolve));

// --- The harness's tools, as Claude Code's MCP client sees them -------------------------------
const schema = { type: "object", properties: { arg: { type: "string" } }, required: ["arg"] };
// The harness's own tools are always loaded. Tools without the mark are deferred to Claude Code's tool search.
const ALWAYS = { "anthropic/alwaysLoad": true };
const TOOLS = [
	{ name: "bash", description: "Run a shell command.", inputSchema: schema, _meta: ALWAYS },
	{ name: "read", description: "Read a file.", inputSchema: schema, annotations: { readOnlyHint: true }, _meta: ALWAYS },
];
const TOOL_MS = 1500;

// --- Throwaway HOME with a fake subscription sign-in -------------------------------------------
const scratch = mkdtempSync(join(tmpdir(), "cielr-spike-"));
const home = join(scratch, "home");
const work = join(scratch, "work");
mkdirSync(join(home, ".claude"), { recursive: true });
mkdirSync(work);
writeFileSync(
	join(home, ".claude", ".credentials.json"),
	JSON.stringify({
		claudeAiOauth: {
			accessToken: "sk-ant-oat01-fake-spike-token",
			refreshToken: "sk-ant-ort01-fake-spike-token",
			expiresAt: Date.now() + 6 * 3600 * 1000,
			scopes: ["user:inference", "user:profile"],
			subscriptionType: "max",
		},
	}),
	{ mode: 0o600 },
);
const ENV = {
	PATH: process.env.PATH,
	HOME: home,
	LANG: "C.UTF-8",
	ANTHROPIC_BASE_URL: `http://127.0.0.1:${upstream.address().port}`,
	HTTPS_PROXY: "http://127.0.0.1:9",
	NO_PROXY: "127.0.0.1,localhost",
	CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: "1",
	DISABLE_TELEMETRY: "1",
	DISABLE_ERROR_REPORTING: "1",
	DISABLE_AUTOUPDATER: "1",
	ENABLE_TOOL_SEARCH: "true",
	CLAUDE_CODE_DISABLE_AUTO_MEMORY: "1",
};
// What the harness answers when Claude Code asks it whether a tool may run: "allow" or "deny".
let hostAnswer = "allow";
const SYSTEM_PROMPT = "You are the spike harness. SYSTEM_PROMPT_MARKER";

const live = new Set();
/**
 * Starts one Claude Code process, answers its `initialize` and MCP control requests, and returns
 * helpers to write frames and wait for events. `toolCalls` records when each tool call started,
 * ended, and whether Claude Code cancelled it.
 */
async function startClaude(sessionArgs, { effort = "high", cwd = work, env = {}, builtinTools = "ToolSearch,WebSearch,WebFetch", allowed = "mcp__cielr,ToolSearch,WebSearch,WebFetch", tools = undefined, permissionMode = "dontAsk" } = {}) {
	const args = [
		"-p",
		"--model", "claude-sonnet-5-5",
		"--effort", effort,
		"--input-format", "stream-json",
		"--output-format", "stream-json",
		"--verbose",
		"--include-partial-messages",
		"--replay-user-messages",
		"--tools", builtinTools,
		"--setting-sources", "",
		"--strict-mcp-config",
		"--mcp-config", JSON.stringify({ mcpServers: { cielr: { type: "sdk", name: "cielr" } } }),
		"--permission-mode", permissionMode,
		"--allowedTools", allowed,
		...sessionArgs,
		...EXTRA_ARGS,
	];
	const child = spawn(CLAUDE, args, { env: { ...ENV, ...EXTRA_ENV, ...env }, cwd, stdio: ["pipe", "pipe", "pipe"], detached: true });
	live.add(child);
	// Keep the last of stderr: an undrained pipe would block Claude Code, and its exit reason is there.
	let stderr = "";
	child.stderr.on("data", (chunk) => (stderr = (stderr + chunk).slice(-600)));
	const exited = new Promise((resolve) => child.on("close", resolve));
	child.stdin.on("error", () => {});
	const send = (value) => child.stdin.write(`${JSON.stringify(value)}\n`);
	const events = [];
	const toolCalls = [];
	const hostRequests = [];
	const waiters = [];
	const controlWaiters = new Map();

	/** Answers one MCP message Claude Code sent for the `cielr` server over the control channel. */
	async function mcp(requestId, message) {
		const reply = (result) =>
			send({
				type: "control_response",
				response: { subtype: "success", request_id: requestId, response: { mcp_response: { jsonrpc: "2.0", id: message.id ?? 0, result } } },
			});
		if (message.method === "initialize")
			return reply({
				protocolVersion: message.params?.protocolVersion ?? "2025-03-26",
				capabilities: { tools: {} },
				serverInfo: { name: "cielr", version: "1" },
			});
		if (message.method === "tools/list") return reply({ tools: tools ?? TOOLS });
		if (message.method === "notifications/cancelled") {
			const call = toolCalls.find((entry) => entry.rpcId === message.params?.requestId);
			if (call) call.cancelled = now();
			return reply({});
		}
		if (message.method === "tools/call") {
			const call = { name: message.params.name, rpcId: message.id, toolUseId: message.params._meta?.["claudecode/toolUseId"], start: now() };
			toolCalls.push(call);
			// Hold the call open, as the harness does while a command runs or an approval is pending.
			await sleep(TOOL_MS);
			call.end = now();
			return reply({ content: [{ type: "text", text: `output of ${call.name} ${message.params.arguments?.arg}` }] });
		}
		return reply({});
	}

	let buffer = "";
	child.stdout.on("data", (chunk) => {
		buffer += chunk;
		for (let end = buffer.indexOf("\n"); end >= 0; end = buffer.indexOf("\n")) {
			const line = buffer.slice(0, end).trim();
			buffer = buffer.slice(end + 1);
			if (!line.startsWith("{")) continue;
			const event = JSON.parse(line);
			if (event.type === "control_request") {
				trace(`  control_request ${event.request.subtype} ${event.request.message?.method ?? ""}`);
				if (event.request.subtype === "mcp_message") void mcp(event.request_id, event.request.message);
				else {
					hostRequests.push(event.request);
					// A permission question to the host: answer as the harness would after asking the user.
					const response = event.request.subtype === "can_use_tool" ? { behavior: hostAnswer, updatedInput: event.request.input, message: "denied by the user" } : {};
					send({ type: "control_response", response: { subtype: "success", request_id: event.request_id, response } });
				}
				continue;
			}
			if (event.type === "control_response") {
				controlWaiters.get(event.response.request_id)?.(event.response);
				continue;
			}
			events.push({ at: now(), event });
			if (event.type === "result") trace(`  result subtype=${event.subtype} text=${JSON.stringify(event.result)}`);
			else if (event.type === "user") trace(`  user echo replay=${event.isReplay === true} ${JSON.stringify(event.message?.content).slice(0, 90)}`);
			else if (event.type === "system") trace(`  system ${event.subtype}`);
			for (const waiter of [...waiters])
				if (waiter.test(event)) {
					waiters.splice(waiters.indexOf(waiter), 1);
					waiter.resolve(event);
				}
		}
	});
	const waitFor = (test, ms = 30_000) =>
		new Promise((resolve, reject) => {
			const timer = setTimeout(() => reject(new Error("timed out waiting for an event")), ms);
			waiters.push({ test, resolve: (event) => (clearTimeout(timer), resolve(event)) });
		});
	let nextControl = 0;
	const control = (request) =>
		new Promise((resolve, reject) => {
			const id = `cielr-${++nextControl}`;
			const timer = setTimeout(() => reject(new Error(`control request ${request.subtype} timed out`)), 15_000);
			controlWaiters.set(id, (response) => (clearTimeout(timer), resolve(response)));
			// A process that exits first, for example on a --resume of an unknown thread, fails the request at once.
			void exited.then((code) => (clearTimeout(timer), reject(new Error(`claude exited with code ${code}: ${stderr.trim().split("\n").at(-1) ?? ""}`))));
			send({ type: "control_request", request_id: id, request });
		});

	const init = await control({ subtype: "initialize", sdkMcpServers: ["cielr"], systemPrompt: SYSTEM_PROMPT });
	return {
		init,
		events,
		toolCalls,
		hostRequests,
		control,
		waitFor,
		user: (text, extra = {}) => send({ type: "user", message: { role: "user", content: [{ type: "text", text }] }, ...extra }),
		result: (ms) => waitFor((event) => event.type === "result", ms),
		results: () => events.filter(({ event }) => event.type === "result"),
		rssMb: () => Math.round(Number(/VmRSS:\s+(\d+)/.exec(readFileSync(`/proc/${child.pid}/status`, "utf8"))[1]) / 1024),
		/** RSS and private memory in MiB, from smaps_rollup. */
		memory: () => {
			const rollup = readFileSync(`/proc/${child.pid}/smaps_rollup`, "utf8");
			const kb = (name) => Number(new RegExp(`${name}:\\s+(\\d+)`).exec(rollup)?.[1] ?? 0);
			return { rss: Math.round(kb("Rss") / 1024), private: Math.round((kb("Private_Clean") + kb("Private_Dirty")) / 1024) };
		},
		/** Voluntary context switches of every thread of the process, a count of wakeups. */
		wakeups: () =>
			readdirSync(`/proc/${child.pid}/task`).reduce(
				(sum, tid) => sum + Number(/voluntary_ctxt_switches:\s+(\d+)/.exec(readFileSync(`/proc/${child.pid}/task/${tid}/status`, "utf8"))?.[1] ?? 0),
				0,
			),
		pid: child.pid,
		/** Kills the process group at once, as a crash would. */
		crash: async () => {
			kill(child);
			await exited;
		},
		close: async () => {
			child.stdin.end();
			await Promise.race([exited, sleep(3000)]);
			kill(child);
		},
	};
}

/** Ends a Claude Code process group. Safe after the process has exited. */
function kill(child) {
	live.delete(child);
	try {
		process.kill(-child.pid, "SIGKILL");
	} catch {
		/* Already gone. */
	}
}

const lastRequest = () => requests.at(-1);
const systemText = (request) => JSON.stringify(request.system);

const MODES = {
	/** Tool turn, plain turn, interrupt, and a turn after the interrupt, all on one process. */
	async basic() {
		const spawnedAt = now();
		const claude = await startClaude(["--no-session-persistence"]);
		check("initialize lists models", Array.isArray(claude.init.response?.models) && claude.init.response.models.length > 0);
		claude.user("RUN_TOOL please");
		await claude.result();
		const first = requests[0];
		check("first request leaves within 1 s of spawn", claude.events[0].at - spawnedAt < 1, `${(claude.events[0].at - spawnedAt).toFixed(2)} s to first event`);
		const offered = first.tools.map((tool) => tool.name).filter((name) => name.startsWith("mcp__"));
		check("the harness's tools are offered, prefixed mcp__cielr__", offered.join() === "mcp__cielr__bash,mcp__cielr__read", first.tools.map((tool) => tool.name).join());
		check("system prompt from initialize reaches the request", systemText(first).includes("SYSTEM_PROMPT_MARKER"));
		check("tool calls carry the tool_use id", claude.toolCalls.every((call) => call.toolUseId?.startsWith("toolu_")));
		check("2 calls of a plain tool run one after the other", claude.toolCalls[1].start >= claude.toolCalls[0].end - 0.05);
		check("the turn ends with 1 result", claude.results().length === 1);
		claude.user("second message");
		await claude.result();
		check("a second turn runs on the same process", requests.length === 3 && lastRequest().messages.length > 3);
		claude.user("SLOW please");
		await claude.waitFor((event) => event.type === "stream_event" && event.event.type === "content_block_start");
		await claude.control({ subtype: "interrupt" });
		const interrupted = await claude.result(15_000);
		check("interrupt ends the turn with error_during_execution", interrupted.subtype === "error_during_execution");
		claude.user("after interrupt");
		const after = await claude.result();
		check("the process answers after an interrupt", after.subtype === "success");
		log(`  rss at end: ${claude.rssMb()} MB`);
		await claude.close();
	},

	/** A read-only tool runs in parallel with another call of itself. */
	async parallel() {
		const claude = await startClaude(["--no-session-persistence"]);
		claude.user("READ_TWICE please");
		await claude.result();
		const [a, b] = claude.toolCalls;
		check("2 calls of a readOnlyHint tool overlap", b.start < a.end - 0.5, `second started ${(b.start - a.start).toFixed(2)} s after the first`);
		await claude.close();
	},

	/** A user frame sent while a tool call is pending joins the running turn. */
	async steer() {
		const claude = await startClaude(["--no-session-persistence"]);
		claude.user("RUN_TOOL please");
		await claude.waitFor((event) => event.type === "stream_event" && event.event.type === "message_stop");
		claude.user("STEERED mid-tool");
		await claude.result();
		await sleep(2500);
		check("a steer during a tool call yields 1 result", claude.results().length === 1);
		check("the steered text reaches the model in the same turn", JSON.stringify(lastRequest().messages).includes("STEERED mid-tool"));
		const echo = claude.events.find(({ event }) => event.type === "user" && JSON.stringify(event.message?.content).includes("STEERED"));
		check("the steer's echo arrives before the result", echo !== undefined && echo.at <= claude.results()[0].at);
		await claude.close();
	},

	/** A user frame sent during the final answer runs as its own turn: 2 results. */
	async "late-steer"() {
		const claude = await startClaude(["--no-session-persistence"]);
		claude.user("SLOW please");
		await claude.waitFor((event) => event.type === "stream_event" && event.event.type === "content_block_start");
		claude.user("LATE steer");
		await claude.result();
		await claude.result(15_000).catch(() => {});
		check("a steer during the final answer yields 2 results", claude.results().length === 2);
		const echo = claude.events.find(({ event }) => event.type === "user" && JSON.stringify(event.message?.content).includes("LATE steer"));
		check("the late steer's echo arrives after the first result", echo !== undefined && echo.at >= claude.results()[0].at);
		await claude.close();
	},

	/** Interrupting a held tool call: Claude Code tells the harness with notifications/cancelled. */
	async "cancel-tool"() {
		const claude = await startClaude(["--no-session-persistence"]);
		claude.user("RUN_TOOL please");
		await claude.waitFor(() => claude.toolCalls.length > 0, 10_000).catch(() => {});
		while (claude.toolCalls.length === 0) await sleep(50);
		const at = now();
		await claude.control({ subtype: "interrupt" });
		const result = await claude.result(15_000);
		check("interrupt during a tool call ends the turn", result.subtype === "error_during_execution", `${(now() - at).toFixed(2)} s`);
		await sleep(300);
		check("Claude Code sends notifications/cancelled for the held call", claude.toolCalls[0].cancelled !== undefined);
		await claude.close();
	},

	/** Thinking level changes without a restart and without text injected into the conversation. */
	async effort() {
		const claude = await startClaude(["--no-session-persistence"], { effort: "low" });
		claude.user("first");
		await claude.result();
		check("--effort sets output_config.effort", lastRequest().output_config?.effort === "low", String(lastRequest().output_config?.effort));
		const response = await claude.control({ subtype: "apply_flag_settings", settings: { effortLevel: "high" } });
		check("apply_flag_settings is accepted", response.subtype === "success");
		claude.user("second");
		await claude.result();
		check("the next request uses the new effort", lastRequest().output_config?.effort === "high", String(lastRequest().output_config?.effort));
		check("no command text was injected", !JSON.stringify(lastRequest().messages).includes("local-command"));
		await claude.close();
	},

	/** A prompt that starts with "/" is a Claude Code command unless a space is put in front. */
	async slash() {
		const claude = await startClaude(["--no-session-persistence"]);
		claude.user("remember ALPHA");
		await claude.result();
		const before = requests.length;
		claude.user(" /clear with a leading space");
		await claude.result();
		check("a leading space sends the text to the model", requests.length === before + 1 && JSON.stringify(lastRequest().messages).includes("/clear with a leading space"));
		check("history is intact after the escaped prompt", JSON.stringify(lastRequest().messages).includes("ALPHA"));
		claude.user("/clear");
		await claude.result(10_000).catch(() => {});
		claude.user("what do you remember");
		await claude.result();
		check("a bare /clear wipes the history (so the harness must escape it)", !JSON.stringify(lastRequest().messages).includes("ALPHA"));
		await claude.close();
	},

	/** /compact as a user frame compacts and reports a compact_boundary. */
	async compact() {
		const claude = await startClaude(["--no-session-persistence"]);
		claude.user("remember BETA");
		await claude.result();
		claude.user("second message");
		await claude.result();
		const requestsBefore = requests.length;
		claude.user("/compact");
		await claude.result(20_000);
		const boundary = claude.events.find(({ event }) => event.type === "system" && event.subtype === "compact_boundary");
		check("/compact emits system compact_boundary", boundary !== undefined);
		const statuses = claude.events.filter(({ event }) => event.type === "system" && event.subtype === "status").map(({ event }) => String(event.status));
		check("a status line with status \"compacting\" marks the start", statuses.includes("compacting"), [...new Set(statuses)].join(", "));
		check("ordinary requests send status \"requesting\", which is not a compaction", statuses.includes("requesting"));
		const done = claude.events.find(({ event }) => event.type === "system" && event.subtype === "status" && event.compact_result !== undefined);
		check("a status line with compact_result reports the outcome", done?.event.compact_result === "success", String(done?.event.compact_result));
		check("/compact asks the model for a summary", requests.length > requestsBefore, `${requests.length - requestsBefore} request(s)`);
		claude.user("after compact");
		await claude.result();
		const firstText = textOf(lastRequest().messages[0]);
		check("the summary replaces the old turns", firstText.includes("continued from a previous conversation"), `${lastRequest().messages.length} messages`);
		if (VERBOSE) console.log(lastRequest().messages.map((message) => `    ${message.role}: ${textOf(message).slice(0, 140).replace(/\n/g, " ")}`).join("\n"));
		await claude.close();
	},

	/** A new process with --resume carries the history, and --fork-session starts a second thread. */
	async resume() {
		const first = "11111111-2222-4333-8444-555555555555";
		const fork = "11111111-2222-4333-8444-666666666666";
		let claude = await startClaude(["--session-id", first]);
		claude.user("remember GAMMA");
		await claude.result();
		await claude.close();
		const at = now();
		claude = await startClaude(["--resume", first]);
		claude.user("after resume");
		await claude.result();
		check("--resume carries the earlier messages", JSON.stringify(lastRequest().messages).includes("GAMMA"), `${(claude.events[0].at - at).toFixed(2)} s to first event`);
		await claude.close();
		claude = await startClaude(["--resume", first, "--fork-session", "--session-id", fork]);
		claude.user("after fork");
		await claude.result();
		check("--fork-session carries the history into a new id", JSON.stringify(lastRequest().messages).includes("GAMMA"));
		await claude.close();
		const folder = join(home, ".claude", "projects");
		const files = readdirSync(folder, { recursive: true }).filter((name) => name.endsWith(".jsonl"));
		check("both session files exist", files.length === 2, files.join(", "));
	},

	/** A fork taken later still starts at the parent's head from fork time, not at its newest turn. */
	async "fork-at"() {
		const first = "22222222-2222-4333-8444-555555555555";
		const fork = "22222222-2222-4333-8444-666666666666";
		let claude = await startClaude(["--session-id", first]);
		claude.user("remember GAMMA");
		await claude.result();
		const head = claude.events.findLast(({ event }) => event.type === "assistant")?.event.uuid;
		check("an assistant line carries a uuid to fork at", typeof head === "string", String(head));
		claude.user("remember DELTA");
		await claude.result();
		// The source stays open: Ciel forks while the source's own process may still be running.
		const forked = await startClaude(["--resume", first, "--fork-session", "--session-id", fork, "--resume-session-at", head]);
		forked.user("after fork");
		await forked.result();
		const sent = JSON.stringify(lastRequest().messages);
		check("the fork has the turn before the fork point", sent.includes("GAMMA"));
		check("the fork lacks the turn after the fork point", !sent.includes("DELTA"));
		await forked.close();
		claude.user("source continues");
		await claude.result();
		check("the source still works after a fork was taken from it while it ran", JSON.stringify(lastRequest().messages).includes("DELTA"));
		await claude.close();
	},

	/** A uuid on a user frame comes back on its echo, so frames can be matched without counting. */
	async "frame-id"() {
		const claude = await startClaude(["--no-session-persistence"]);
		const id = "33333333-2222-4333-8444-555555555555";
		claude.user("hello", { uuid: id });
		await claude.result();
		const echo = claude.events.find(({ event }) => event.type === "user" && event.isReplay === true);
		check("the echo carries the frame's uuid", echo?.event.uuid === id, String(echo?.event.uuid));
		await claude.close();
	},

	/** CLAUDE_CODE_ENTRYPOINT labels the session, as Ciel does for its own Claude sessions. */
	async entrypoint() {
		const claude = await startClaude(["--no-session-persistence"], { env: { CLAUDE_CODE_ENTRYPOINT: "cielr" } });
		claude.user("hello");
		const result = await claude.result();
		check("a turn works with CLAUDE_CODE_ENTRYPOINT=cielr", result.subtype === "success");
		check("the request names the entrypoint", systemText(lastRequest()).includes("cc_entrypoint=cielr"), /cc_entrypoint=[^;"]+/.exec(systemText(lastRequest()))?.[0]);
		await claude.close();
	},

	/** A fork started from another folder cannot find the source thread by id. */
	async "fork-cwd"() {
		const first = "44444444-2222-4333-8444-555555555555";
		const fork = "44444444-2222-4333-8444-666666666666";
		const other = join(scratch, "other");
		mkdirSync(other, { recursive: true });
		let claude = await startClaude(["--session-id", first]);
		claude.user("remember GAMMA");
		await claude.result();
		await claude.close();
		const sourceFile = join(home, ".claude", "projects", readdirSync(join(home, ".claude", "projects"))[0], `${first}.jsonl`);
		let byId = "worked";
		try {
			claude = await startClaude(["--resume", first, "--fork-session", "--session-id", fork], { cwd: other });
			claude.user("after fork by id");
			await claude.result(8000);
			if (!JSON.stringify(lastRequest().messages).includes("GAMMA")) byId = "started without the history";
			await claude.close();
		} catch (error) {
			byId = `failed: ${error.message}`;
		}
		log(`  fork by id from another folder: ${byId}`);
		let byPath = "worked";
		try {
			claude = await startClaude(["--resume", sourceFile, "--fork-session", "--session-id", "44444444-2222-4333-8444-777777777777"], { cwd: other });
			claude.user("after fork by path");
			await claude.result(8000);
			if (!JSON.stringify(lastRequest().messages).includes("GAMMA")) byPath = "started without the history";
			await claude.close();
		} catch (error) {
			byPath = `failed: ${error.message}`;
		}
		log(`  fork by transcript path from another folder: ${byPath}`);
		check("a fork from another folder works by id or by path", byId === "worked" || byPath === "worked", `id: ${byId}; path: ${byPath}`);
	},

	/** Prints memory after start, after a turn and at rest, and wakeups while idle. Not a pass or fail check. */
	async memory() {
		const at = now();
		const claude = await startClaude(["--no-session-persistence"]);
		const startMs = Math.round((now() - at) * 1000);
		await sleep(500);
		const afterStart = claude.memory();
		claude.user("RUN_TOOL please");
		await claude.result();
		claude.user("second message");
		await claude.result();
		const afterTurns = claude.memory();
		await sleep(3000);
		const before = claude.wakeups();
		await sleep(10_000);
		const idle = claude.memory();
		log(`  start ${startMs} ms | after start rss ${afterStart.rss} private ${afterStart.private} | after 2 turns rss ${afterTurns.rss} private ${afterTurns.private} | idle rss ${idle.rss} private ${idle.private} | ${((claude.wakeups() - before) / 10).toFixed(1)} wakeups/s idle`);
		await claude.close();
	},

	/** Prints the model rows Claude Code offers. Not a pass or fail check beyond their shape. */
	async models() {
		const claude = await startClaude(["--no-session-persistence"]);
		const rows = claude.init.response?.models ?? [];
		for (const row of rows) log(`  value=${row.value} resolvedModel=${row.resolvedModel} displayName=${row.displayName} efforts=${JSON.stringify(row.supportedEffortLevels)} description=${JSON.stringify(row.description)?.slice(0, 70)}`);
		check("each row has a value and a resolvedModel", rows.length > 0 && rows.every((row) => typeof row.value === "string" && typeof row.resolvedModel === "string"));
		log(`  claude_code_version in init: ${claude.events.find(({ event }) => event.type === "system" && event.subtype === "init")?.event.claude_code_version}`);
		await claude.close();
	},

	/** How a thread restarts after Claude Code died in its first turn, for a new thread and for a fork. */
	async restart() {
		const unknown = "55555555-2222-4333-8444-000000000000";
		const at = now();
		const missing = await startClaude(["--resume", unknown]).then(() => "started", (error) => error.message);
		check("--resume of an unknown thread fails fast", missing.includes("exited"), `${Math.round((now() - at) * 1000)} ms: ${missing.slice(0, 90)}`);

		// A new thread killed 150 ms into its first turn.
		const early = "55555555-2222-4333-8444-111111111111";
		let claude = await startClaude(["--session-id", early]);
		claude.user("RUN_TOOL please");
		await sleep(150);
		await claude.crash();
		const earlyResume = await startClaude(["--resume", early]).then(async (next) => (await next.close(), "started"), (error) => error.message);
		log(`  new thread killed after 150 ms, then --resume: ${earlyResume.slice(0, 90)}`);
		const reuse = await startClaude(["--session-id", early]).then(async (next) => (await next.close(), "started"), (error) => error.message);
		log(`  the same --session-id again: ${reuse.slice(0, 90)}`);

		// A new thread killed while its first tool call is held.
		const late = "55555555-2222-4333-8444-222222222222";
		claude = await startClaude(["--session-id", late]);
		claude.user("remember GAMMA then RUN_TOOL");
		while (claude.toolCalls.length === 0) await sleep(50);
		await sleep(600);
		await claude.crash();
		const lateResume = await startClaude(["--resume", late]).then((next) => next, (error) => error.message);
		if (typeof lateResume === "string") check("a thread killed mid-tool resumes", false, lateResume.slice(0, 90));
		else {
			lateResume.user("continue");
			await lateResume.result();
			check("a thread killed mid-tool resumes with its history", JSON.stringify(lastRequest().messages).includes("GAMMA"));
			await lateResume.close();
		}

		// A fork killed early in its first turn, then tried again with the fork flags and a fresh id.
		const source = "55555555-2222-4333-8444-333333333333";
		claude = await startClaude(["--session-id", source]);
		claude.user("remember OMEGA");
		await claude.result();
		await claude.close();
		const forkA = "55555555-2222-4333-8444-444444444444";
		claude = await startClaude(["--resume", source, "--fork-session", "--session-id", forkA]);
		claude.user("RUN_TOOL please");
		while (claude.toolCalls.length === 0) await sleep(50);
		await sleep(600);
		await claude.crash();
		const sameFlags = await startClaude(["--resume", source, "--fork-session", "--session-id", forkA]).then(async (next) => (await next.close(), "started"), (error) => error.message);
		log(`  fork killed mid-tool, then the same fork flags: ${sameFlags.slice(0, 90)}`);
		const resumeFork = await startClaude(["--resume", forkA]).then((next) => next, (error) => error.message);
		if (typeof resumeFork === "string") log(`  fork killed mid-tool, then --resume <fork>: ${resumeFork.slice(0, 90)}`);
		else {
			resumeFork.user("continue");
			await resumeFork.result();
			check("a fork killed mid-tool resumes by its own id with the source's history", JSON.stringify(lastRequest().messages).includes("OMEGA"));
			await resumeFork.close();
		}
		const forkB = "55555555-2222-4333-8444-555555555555";
		const fresh = await startClaude(["--resume", source, "--fork-session", "--session-id", forkB]).then((next) => next, (error) => error.message);
		if (typeof fresh === "string") check("the fork flags with a fresh id always work", false, fresh.slice(0, 90));
		else {
			fresh.user("hello");
			await fresh.result();
			check("the fork flags with a fresh id always work", JSON.stringify(lastRequest().messages).includes("OMEGA"));
			await fresh.close();
		}
	},

	/**
	 * Claude Code's own tool search defers most of the harness's tools: the request carries only the
	 * always-loaded ones, and a tool found by search is called without the tool list at the front changing.
	 */
	async "tool-search"() {
		const own = TOOLS;
		const ciel = Array.from({ length: 40 }, (_, index) => ({
			name: `ciel_tool_${index}`,
			description: `Ciel tool number ${index}. ${"It does a specific thing with several parameters. ".repeat(12)}`,
			inputSchema: { type: "object", properties: { arg: { type: "string" }, other: { type: "number" } }, required: ["arg"] },
		}));
		const all = JSON.stringify([...own, ...ciel]).length;
		const claude = await startClaude(["--no-session-persistence"], { tools: [...own, ...ciel] });
		claude.user("SEARCH_TOOL please");
		await claude.result();
		const first = requests[0];
		const names = (request) => request.tools.map((tool) => tool.name);
		check("the first request carries the always-loaded tools and the search tool, and none of the deferred ones", names(first).includes("mcp__cielr__bash") && names(first).includes("ToolSearch") && !names(first).some((name) => name.includes("ciel_tool")), `${JSON.stringify(first.tools).length} bytes in the request, ${all} bytes of deferred schemas kept out: ${names(first).join()}`);
		check("deferred tools are named in a message, not in the tool list", !names(first).some((name) => name.includes("ciel_tool")) && JSON.stringify(first.messages).includes("ciel_tool_7"));
		const called = claude.toolCalls.find((call) => call.name === "ciel_tool_7");
		check("a tool found by search is called through the harness", called !== undefined);
		const last = lastRequest();
		const front = (request) => JSON.stringify(request.tools.filter((tool) => !tool.name.includes("ciel_tool")));
		check("the tools at the front of the request never change", front(first) === front(last));
		const found = last.tools.find((tool) => tool.name === "mcp__cielr__ciel_tool_7");
		log(`  after discovery: ${last.tools.length} tools, found tool entry: ${JSON.stringify(found)?.slice(0, 160)}`);
		log(`  search result block: ${JSON.stringify(last.messages.flatMap((message) => (Array.isArray(message.content) ? message.content : [])).find((block) => block.type === "tool_result" && JSON.stringify(block).includes("ciel_tool_7")))?.slice(0, 260)}`);
		await claude.close();
	},

	/** Exploration: Claude Code's own auto mode, with the harness answering what its reviewer does not approve. */
	async "auto-probe"() {
		const claude = await startClaude(["--no-session-persistence", "--permission-prompts", "host"], { permissionMode: "auto", allowed: "ToolSearch" });
		claude.user("RUN_TOOL please");
		await claude.result(40_000).catch((error) => log(`  no result: ${error.message}`));
		log(`  permission mode in init: ${claude.events.find(({ event }) => event.type === "system" && event.subtype === "init")?.event.permissionMode}`);
		requests.forEach((request, index) => {
			const last = request.messages.at(-1);
			log(`  request ${index + 1}: model=${request.model} tools=${(request.tools ?? []).map((tool) => tool.name).join("|")} system=${JSON.stringify(request.system).slice(0, 200)} last=${textOf(last).slice(0, 200).replace(/\n/g, " ")}`);
		});
		log(`  control requests from Claude Code: ${JSON.stringify(claude.hostRequests).slice(0, 900)}`);
		log(`  tool calls that reached the harness: ${claude.toolCalls.length}`);
		await claude.close();
	},
};

const wanted = process.argv.slice(2).length ? process.argv.slice(2) : Object.keys(MODES).filter((mode) => mode !== "memory" && !mode.endsWith("-probe"));
try {
	for (const mode of wanted) {
		if (!MODES[mode]) throw new Error(`unknown mode ${mode}`);
		requests.length = 0;
		log(`mode ${mode}`);
		try {
			await MODES[mode]();
		} catch (error) {
			check(`${mode} ran to the end`, false, error.message);
		}
	}
} finally {
	for (const child of [...live]) kill(child);
	upstream.close();
	upstream.closeAllConnections();
	rmSync(scratch, { recursive: true, force: true });
}
log(failures ? `${failures} check(s) FAILED` : "all checks passed");
process.exit(failures ? 1 : 0);
