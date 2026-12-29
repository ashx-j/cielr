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
import { randomUUID } from "node:crypto";
import { mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { basename, join } from "node:path";
import { isDeepStrictEqual } from "node:util";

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
let capture;
let firstRequestAt;
let searchId;
let discoveredCallId;
const searchedTool = "mcp__cielr__ciel_tool_7";
const front = (request) => request.tools.filter((tool) => !tool.name.includes("ciel_tool"));
const hasOwnTools = (request) => TOOLS.every(({ name }) => request.tools.some((tool) =>
	tool.name === `mcp__cielr__${name}` && !tool.defer_loading && tool.input_schema?.type === "object"));

function discovered(request, lastUser) {
	const result = lastUser.content.find((block) => block.type === "tool_result" && block.tool_use_id === searchId);
	const tool = request.tools.find((entry) => entry.name === searchedTool);
	return hasOwnTools(request) && !result?.is_error && Array.isArray(result?.content) &&
		result.content.some((block) => block.type === "tool_reference" && block.tool_name === searchedTool) &&
		tool?.defer_loading === true && tool.input_schema?.type === "object" &&
		tool.input_schema.properties?.arg?.type === "string" &&
		isDeepStrictEqual(front(request), front(requests[0]));
}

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
	const receivedAt = now();
	const chunks = [];
	req.on("data", (chunk) => chunks.push(chunk));
	req.on("end", () => {
		try {
			respond(req, res, Buffer.concat(chunks).toString("utf8"), receivedAt);
		} catch (error) {
			check("upstream request", false, error.message);
			res.writeHead(400).end();
		}
	});
});

function respond(req, res, body, receivedAt) {
	if (req.method !== "POST" || !req.url.startsWith("/v1/messages") || req.url.includes("count_tokens"))
		return res.writeHead(200, { "content-type": "application/json" }).end("{}");
	const parsed = JSON.parse(body);
	requests.push(parsed);
	const n = requests.length;
	if (OUT) writeFileSync(join(OUT, `${capture}-request-${n}.json`), body);
	trace(`upstream request ${n}: model=${parsed.model} effort=${parsed.output_config?.effort} messages=${parsed.messages.length}`);
	const lastUser = parsed.messages.findLast((message) => message.role === "user");
	const text = textOf(lastUser);
	if (text.includes("RUN_TOOL please")) firstRequestAt ??= receivedAt;
	const hasToolResult = Array.isArray(lastUser.content) && lastUser.content.some((block) => block.type === "tool_result");
	const twoCalls = (tool) => [
		{ type: "text", text: "calling tools" },
		{ type: "tool_use", id: `toolu_${n}a`, name: `mcp__cielr__${tool}`, input: { arg: "one" } },
		{ type: "tool_use", id: `toolu_${n}b`, name: `mcp__cielr__${tool}`, input: { arg: "two" } },
	];
	// SEARCH_TOOL: first ask Claude Code's tool search for a deferred tool, then call that tool.
	const lastAssistant = parsed.messages.findLast((message) => message.role === "assistant");
	const search = Array.isArray(lastAssistant?.content) && lastAssistant.content.find((block) => block.type === "tool_use" && block.name === "ToolSearch");
	if (searchId && n === 2) {
		if (search?.id !== searchId || !hasToolResult || !discovered(parsed, lastUser)) {
			check("ToolSearch returns the requested reference and deferred schema with an unchanged tool list", false);
			return answer(res, [{ type: "text", text: "discovery failed" }], "end_turn");
		}
		discoveredCallId = `toolu_${n}c`;
		return answer(res, [{ type: "tool_use", id: discoveredCallId, name: searchedTool, input: { arg: "found" } }], "tool_use");
	}
	if (!hasToolResult && text.includes("SEARCH_TOOL")) {
		searchId = `toolu_${n}s`;
		return answer(res, [{ type: "tool_use", id: searchId, name: "ToolSearch", input: { query: `select:${searchedTool}`, max_results: 5 } }], "tool_use");
	}
	if (hasToolResult) return answer(res, [{ type: "text", text: `saw tool result (request ${n})` }], "end_turn");
	if (text.includes("RUN_TOOL")) return answer(res, twoCalls("bash"), "tool_use");
	if (text.includes("READ_TWICE")) return answer(res, twoCalls("read"), "tool_use");
	if (text.includes("SLOW")) return answer(res, [{ type: "text", text: "slow answer" }], "end_turn", 3000);
	return answer(res, [{ type: "text", text: `plain answer (request ${n})` }], "end_turn");
}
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

const live = new Map();
/**
 * Starts one Claude Code process, answers its `initialize` and MCP control requests, and returns
 * helpers to write frames and wait for events. `toolCalls` records when each tool call started,
 * ended, and whether Claude Code cancelled it.
 */
async function startClaude(sessionArgs, { effort = "high", cwd = work, env = {}, holdTool = false, initMs = 15_000, builtinTools = "ToolSearch,WebSearch,WebFetch", allowed = "mcp__cielr,ToolSearch,WebSearch,WebFetch", tools = undefined, permissionMode = "dontAsk" } = {}) {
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
	const held = holdTool ? Promise.withResolvers() : undefined;
	// Keep the last of stderr: an undrained pipe would block Claude Code, and its exit reason is there.
	let stderr = "";
	child.stderr.setEncoding("utf8").on("data", (chunk) => (stderr = (stderr + chunk).slice(-600)));

	child.stdin.on("error", () => {});
	const send = (value) => child.stdin.write(`${JSON.stringify(value)}\n`);
	const events = [];
	const toolCalls = [];
	const hostRequests = [];
	const waiters = new Set();
	let failure;
	let closing = false;
	function fail(error) {
		failure ??= error;
		for (const waiter of waiters) waiter.reject(failure);
	}
	child.on("error", fail);
	child.stdout.on("error", fail);
	child.stderr.on("error", fail);
	const exited = new Promise((resolve) => child.on("close", (code) => {
		if (!closing) fail(Object.assign(new Error(`claude exited with code ${code}: ${stderr.trim()}`), { code, stderr }));
		resolve();
	}));
	live.set(child, exited);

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
			if (held) await held.promise;
			else await sleep(TOOL_MS);
			call.end = now();
			return reply({ content: [{ type: "text", text: `output of ${call.name} ${message.params.arguments?.arg}` }] });
		}
		return reply({});
	}

	function receive(event) {
		if (event.type === "control_request") {
			trace(`  control_request ${event.request.subtype} ${event.request.message?.method ?? ""}`);
			if (event.request.subtype === "mcp_message") mcp(event.request_id, event.request.message).catch(fail);
			else {
				hostRequests.push(event.request);
				const response = event.request.subtype === "can_use_tool" ? { behavior: hostAnswer, updatedInput: event.request.input, message: "denied by the user" } : {};
				send({ type: "control_response", response: { subtype: "success", request_id: event.request_id, response } });
			}
		} else if (event.type !== "control_response") {
			if (!event.type || (event.type === "user" && event.message?.content == null)) throw new Error("incomplete Claude frame");
			events.push({ at: now(), event });
			if (event.type === "result") trace("  result", event.subtype, event.result);
			else if (event.type === "user") trace("  user echo", event.isReplay === true, JSON.stringify(event.message.content).slice(0, 90));
			else if (event.type === "system") trace("  system", event.subtype);
		}
		for (const waiter of waiters) {
			if (waiter.test(event)) waiter.resolve(event);
		}
	}

	let buffer = "";
	child.stdout.setEncoding("utf8").on("data", (chunk) => {
		buffer += chunk;
		try {
			for (let end = buffer.indexOf("\n"); end >= 0; end = buffer.indexOf("\n")) {
				const line = buffer.slice(0, end).trim();
				buffer = buffer.slice(end + 1);
				if (line.startsWith("{")) receive(JSON.parse(line));
			}
		} catch (error) {
			fail(error);
		}
	});
	const waitFor = (test, ms = 30_000, description = "an event") =>
		new Promise((resolve, reject) => {
			if (failure) return reject(failure);
			const finish = (settle) => (value) => {
				clearTimeout(timer);
				waiters.delete(waiter);
				settle(value);
			};
			const waiter = { test, resolve: finish(resolve), reject: finish(reject) };
			const timer = setTimeout(() => waiter.reject(new Error(`timed out waiting for ${description}`)), ms);
			waiters.add(waiter);
		});
	let nextControl = 0;
	async function control(request, ms = 15_000) {
		const id = `cielr-${++nextControl}`;
		const reply = waitFor((event) => event.type === "control_response" && event.response.request_id === id, ms, request.subtype);
		send({ type: "control_request", request_id: id, request });
		return (await reply).response;
	}
	const result = (ms) => waitFor((event) => event.type === "result", ms, "a result");

	const init = await control({ subtype: "initialize", sdkMcpServers: ["cielr"], systemPrompt: SYSTEM_PROMPT }, initMs);
	if (init.subtype !== "success") throw new Error("initialize failed: " + init.error);
	return {
		init,
		events,
		toolCalls,
		hostRequests,
		control,
		waitFor,
		user: (text, extra = {}) => send({ type: "user", message: { role: "user", content: [{ type: "text", text }] }, ...extra }),
		result,
		async waitForTool() {
			await waitFor((event) => toolCalls.length > 0 || event.type === "result", 10_000, "a tool call");
			if (events.some(({ event }) => event.type === "result") || toolCalls[0].cancelled !== undefined)
				throw new Error("turn ended before a tool could be held");
		},
		releaseTool: held?.resolve,
		async interrupt() {
			const [interrupted, ack] = await Promise.all([result(15_000), control({ subtype: "interrupt" })]);
			if (ack.subtype !== "success") throw new Error("interrupt failed: " + ack.error);
			return interrupted;
		},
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
			if (failure) throw failure;
			if (held && (toolCalls[0].cancelled !== undefined || events.some(({ event }) => event.type === "result")))
				throw new Error("tool no longer pending at crash");
			await kill(child);
		},
		close: async () => {
			if (failure) throw failure;
			closing = true;
			child.stdin.end();
			await Promise.race([exited, sleep(3000)]);
			await kill(child);
			if (failure) throw failure;
		},
	};
}

/** Ends a Claude Code process group. Safe after the process has exited. */
async function kill(child) {
	const exited = live.get(child);
	if (child.pid && child.exitCode == null && child.signalCode == null) {
		try {
			if (process.platform === "win32") child.kill("SIGKILL");
			else process.kill(-child.pid, "SIGKILL");
		} catch {
			/* Already gone. */
		}
	}
	await exited;
	live.delete(child);
}

const lastRequest = () => requests.at(-1);
const systemText = (request) => JSON.stringify(request.system);

function toolIdsMatch(claude) {
	const blocks = claude.events
		.filter(({ event }) => event.type === "stream_event" && event.event.type === "content_block_start")
		.map(({ event }) => event.event.content_block)
		.filter((block) => block.type === "tool_use");
	return blocks.length === 2 && claude.toolCalls.length === 2 && blocks[0].id !== blocks[1].id &&
		blocks.every((block, index) => {
			const call = claude.toolCalls[index];
			return block.id && block.id === call.toolUseId && block.name === `mcp__cielr__${call.name}`;
		});
}

function steerOrder(claude, uuid) {
	return claude.events.flatMap(({ event }) => {
		if (event.type === "result") return ["result"];
		if (event.type === "user" && event.uuid === uuid && event.isReplay) return ["echo"];
		return [];
	}).join();
}

function compaction(events) {
	return events.map(({ event }) => event).filter((event) => event.type === "system" && (
		event.subtype === "compact_boundary" ||
		(event.subtype === "status" && (event.status === "compacting" || event.compact_result !== undefined))
	));
}

async function turn(claude, prompt, history = [], ms) {
	const before = requests.length;
	claude.user(prompt);
	const result = await claude.result(ms);
	if (result.subtype !== "success" || result.is_error) throw new Error(`${prompt} failed: ${result.subtype}`);
	const messages = requests[before]?.messages;
	const users = messages?.filter((message) => message.role === "user").map(textOf);
	if (!users?.at(-1)?.includes(prompt)) throw new Error(`no new request for "${prompt}"`);
	for (const marker of history) {
		if (!users.slice(0, -1).some((text) => text.includes(marker))) throw new Error(`"${prompt}" lost "${marker}"`);
	}
	return messages;
}

function transcriptPath(id) {
	const folder = join(home, ".claude", "projects");
	const file = readdirSync(folder, { recursive: true }).find((name) => basename(name) === `${id}.jsonl`);
	if (!file) throw new Error(`missing transcript for ${id}`);
	return join(folder, file);
}

async function expectExit(args, diagnostic) {
	try {
		await startClaude(args, { initMs: 2000 });
	} catch (error) {
		if (error.code === 1 && error.stderr?.includes(diagnostic)) return;
		throw error;
	}
	throw new Error(`expected Claude to exit with "${diagnostic}"`);
}

const MODES = {
	/** Tool turn, plain turn, interrupt, and a turn after the interrupt, all on one process. */
	async basic() {
		const spawnedAt = now();
		const claude = await startClaude(["--no-session-persistence"]);
		check("initialize lists models", Array.isArray(claude.init.response?.models) && claude.init.response.models.length > 0);
		claude.user("RUN_TOOL please");
		await claude.result();
		const first = requests[0];
		const delay = firstRequestAt - spawnedAt;
		check("first request arrives within 1 s of spawn", delay < 1, `${delay.toFixed(2)} s to first request`);
		const offered = first.tools.map((tool) => tool.name).filter((name) => name.startsWith("mcp__"));
		check("the harness's tools are offered, prefixed mcp__cielr__", offered.join() === "mcp__cielr__bash,mcp__cielr__read", first.tools.map((tool) => tool.name).join());
		check("system prompt from initialize reaches the request", systemText(first).includes("SYSTEM_PROMPT_MARKER"));
		check("tool calls carry the tool_use id", toolIdsMatch(claude));
		check("2 calls of a plain tool run one after the other", claude.toolCalls[1].start >= claude.toolCalls[0].end - 0.05);
		check("the turn ends with 1 result", claude.results().length === 1);
		claude.user("second message");
		await claude.result();
		check("a second turn runs on the same process", requests.length === 3 && lastRequest().messages.length > 3);
		claude.user("SLOW please");
		await claude.waitFor((event) => event.type === "stream_event" && event.event.type === "content_block_start");
		const interrupted = await claude.interrupt();
		check("interrupt ends the turn with error_during_execution", interrupted.subtype === "error_during_execution");
		claude.user("after interrupt");
		const after = await claude.result();
		check("the process answers after an interrupt", after.subtype === "success");
		if (process.platform === "linux") log(`  rss at end: ${claude.rssMb()} MB`);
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
		const claude = await startClaude(["--no-session-persistence"], { holdTool: true });
		claude.user("RUN_TOOL please");
		await claude.waitForTool();
		const uuid = randomUUID();
		claude.user("STEERED mid-tool", { uuid });
		claude.releaseTool();
		await claude.result();
		await sleep(2500);
		check("the steered text reaches the model in the same turn", JSON.stringify(lastRequest().messages).includes("STEERED mid-tool"));
		check("the steer's echo arrives before the only result", steerOrder(claude, uuid) === "echo,result");
		await claude.close();
	},

	/** A user frame sent during the final answer runs as its own turn: 2 results. */
	async "late-steer"() {
		const claude = await startClaude(["--no-session-persistence"]);
		claude.user("SLOW please");
		await claude.waitFor((event) => event.type === "stream_event" && event.event.type === "content_block_start");
		const uuid = randomUUID();
		claude.user("LATE steer", { uuid });
		await claude.waitFor((event) => event.type === "result" && claude.results().length >= 2, 15_000);
		check("the late steer's echo arrives between the 2 results", steerOrder(claude, uuid) === "result,echo,result");
		await claude.close();
	},

	/** Interrupting a held tool call: Claude Code tells the harness with notifications/cancelled. */
	async "cancel-tool"() {
		const claude = await startClaude(["--no-session-persistence"], { holdTool: true });
		claude.user("RUN_TOOL please");
		await claude.waitForTool();
		const at = now();
		const result = await claude.interrupt();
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
		await turn(claude, "remember BETA");
		await turn(claude, "second message");
		check("ordinary requests report requesting without compaction", !compaction(claude.events).length &&
			claude.events.some(({ event }) => event.type === "system" && event.subtype === "status" && event.status === "requesting"));
		const requestsBefore = requests.length;
		const start = claude.events.length;
		claude.user("/compact");
		const result = await claude.result(20_000);
		const end = claude.events.findIndex((entry) => entry.event === result);
		const steps = compaction(claude.events.slice(start, end));
		check("/compact reports compacting, success and boundary in order", result.subtype === "success" && !result.is_error &&
			steps.length === 3 && steps[0].status === "compacting" && steps[1].status === null &&
			steps[1].compact_result === "success" && steps[2].subtype === "compact_boundary");
		check("/compact asks the model for a summary", requests.length > requestsBefore, `${requests.length - requestsBefore} request(s)`);
		const messages = await turn(claude, "after compact");
		check("no compaction events outside /compact", !compaction(claude.events.slice(end + 1)).length);
		const firstText = textOf(messages[0]);
		check("the summary replaces the old turns", firstText.includes("continued from a previous conversation"), `${lastRequest().messages.length} messages`);
		if (VERBOSE) console.log(lastRequest().messages.map((message) => `    ${message.role}: ${textOf(message).slice(0, 140).replace(/\n/g, " ")}`).join("\n"));
		await claude.close();
	},

	/** A new process with --resume carries the history, and --fork-session starts a second thread. */
	async resume() {
		const first = "11111111-2222-4333-8444-555555555555";
		const fork = "11111111-2222-4333-8444-666666666666";
		let claude = await startClaude(["--session-id", first]);
		await turn(claude, "remember GAMMA");
		await claude.close();
		claude = await startClaude(["--resume", first]);
		await turn(claude, "after resume", ["GAMMA"]);
		await claude.close();
		const source = readFileSync(transcriptPath(first));
		claude = await startClaude(["--resume", first, "--fork-session", "--session-id", fork]);
		await turn(claude, "after fork", ["GAMMA", "after resume"]);
		await claude.close();
		check("the fork has its own transcript and leaves the source untouched", readFileSync(transcriptPath(fork)).length > 0 && readFileSync(transcriptPath(first)).equals(source));
	},

	/** A fork taken later still starts at the parent's head from fork time, not at its newest turn. */
	async "fork-at"() {
		const first = "22222222-2222-4333-8444-555555555555";
		const fork = "22222222-2222-4333-8444-666666666666";
		const claude = await startClaude(["--session-id", first]);
		await turn(claude, "remember GAMMA");
		const head = claude.events.findLast(({ event }) => event.type === "assistant")?.event.uuid;
		check("an assistant line carries a uuid to fork at", typeof head === "string", String(head));
		await turn(claude, "remember DELTA");
		// The source stays open: Ciel forks while the source's own process may still be running.
		const forked = await startClaude(["--resume", first, "--fork-session", "--session-id", fork, "--resume-session-at", head]);
		const messages = await turn(forked, "after fork", ["GAMMA"]);
		check("the fork lacks the turn after the fork point", !JSON.stringify(messages).includes("DELTA"));
		await forked.close();
		await turn(claude, "source continues", ["DELTA"]);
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

	/** A fork started from another folder must still find its source by id. */
	async "fork-cwd"() {
		const first = "44444444-2222-4333-8444-555555555555";
		const fork = "44444444-2222-4333-8444-666666666666";
		const other = join(scratch, "other");
		mkdirSync(other, { recursive: true });
		const source = await startClaude(["--session-id", first]);
		await turn(source, "remember GAMMA");
		await source.close();
		const claude = await startClaude(["--resume", first, "--fork-session", "--session-id", fork], { cwd: other });
		await turn(claude, "after fork by id", ["GAMMA"], 8000);
		await claude.close();
		try {
			const byPath = await startClaude(["--resume", transcriptPath(first), "--fork-session", "--session-id", randomUUID()], { cwd: other });
			await turn(byPath, "after fork by path", ["GAMMA"], 8000);
			await byPath.close();
			log("  fork by transcript path also worked");
		} catch (error) {
			log("  optional fork by transcript path failed:", error.message);
		}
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
		await expectExit(["--resume", unknown], "No conversation found");

		// At 150 ms Claude Code may not yet have written the first turn.
		const early = "55555555-2222-4333-8444-111111111111";
		let claude = await startClaude(["--session-id", early]);
		claude.user("RUN_TOOL please");
		await sleep(150);
		await claude.crash();
		try {
			claude = await startClaude(["--resume", early]);
		} catch (error) {
			if (error.code !== 1 || !error.stderr?.includes("No conversation found")) throw error;
			claude = await startClaude(["--session-id", randomUUID()]);
		}
		await turn(claude, "continue after early crash");
		await claude.close();

		async function crashDuringTool(args, prompt) {
			const child = await startClaude(args, { holdTool: true });
			child.user(prompt);
			await child.waitForTool();
			await sleep(600);
			await child.crash();
			await expectExit(args, "Session ID is already in use");
		}

		const late = "55555555-2222-4333-8444-222222222222";
		await crashDuringTool(["--session-id", late], "remember GAMMA then RUN_TOOL");
		claude = await startClaude(["--resume", late]);
		await turn(claude, "continue", ["GAMMA"]);
		await claude.close();

		const source = "55555555-2222-4333-8444-333333333333";
		claude = await startClaude(["--session-id", source]);
		await turn(claude, "remember OMEGA");
		await claude.close();
		const forkA = "55555555-2222-4333-8444-444444444444";
		const forkArgs = ["--resume", source, "--fork-session", "--session-id"];
		await crashDuringTool([...forkArgs, forkA], "RUN_TOOL please");
		claude = await startClaude(["--resume", forkA]);
		await turn(claude, "continue fork", ["OMEGA"]);
		await claude.close();
		const forkB = "55555555-2222-4333-8444-555555555555";
		claude = await startClaude([...forkArgs, forkB]);
		await turn(claude, "hello", ["OMEGA"]);
		await claude.close();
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
		await turn(claude, "SEARCH_TOOL please");
		const first = requests[0];
		const names = first.tools.map((tool) => tool.name);
		check("the first request carries ToolSearch and defers the Ciel tools", names.includes("ToolSearch") &&
			!names.some((name) => name.includes("ciel_tool")) && JSON.stringify(first.messages).includes("ciel_tool_7"),
			`${JSON.stringify(first.tools).length} bytes in the request, ${all} bytes of tools: ${names.join()}`);
		check("both always-loaded definitions stay unchanged on every request", hasOwnTools(first) &&
			requests.every((request) => isDeepStrictEqual(front(request), front(first))));
		check("the discovered tool reaches the harness", discoveredCallId && claude.toolCalls.some((call) =>
			call.name === "ciel_tool_7" && call.toolUseId === discoveredCallId));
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
	for (const [index, mode] of wanted.entries()) {
		if (!Object.hasOwn(MODES, mode)) throw new Error(`unknown mode ${mode}`);
		capture = `${index + 1}-${mode}`;
		requests.length = 0;
		firstRequestAt = undefined;
		searchId = undefined;
		discoveredCallId = undefined;
		log(`mode ${mode}`);
		try {
			await MODES[mode]();
		} catch (error) {
			check(`${mode} ran to the end`, false, error.message);
		} finally {
			await Promise.all([...live.keys()].map(kill));
		}
	}
} finally {
	upstream.close();
	upstream.closeAllConnections();
	rmSync(scratch, { recursive: true, force: true });
}
log(failures ? `${failures} check(s) FAILED` : "all checks passed");
process.exit(failures ? 1 : 0);
