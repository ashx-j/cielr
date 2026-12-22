// Live check: after the model loads an MCP tool through Claude Code's tool search, does the next
// request still read the thread from the prompt cache? It runs `cielr acp --route claude` with a
// local MCP server as Ciel's, and makes about 4 requests to Haiku with the real sign-in.
//
// Usage: CIELR=/path/to/cielr node spike/claude-tool-search-cache.mjs
// CIELR_CLAUDE_PATH and CIELR_CLAUDE_CONFIG_DIR are cielR's own. It prints each request's tokens,
// and exits 1 when a request read less than 90% of the one before it from the cache.
import { spawn } from "node:child_process";
import { mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync } from "node:fs";
import { createServer } from "node:http";
import { homedir, tmpdir } from "node:os";
import { basename, join } from "node:path";
import { createInterface } from "node:readline";

const CODE = "4711-teal";
let calls = 0;
const mcp = createServer(async (req, res) => {
	let body = "";
	for await (const chunk of req) body += chunk;
	const message = body ? JSON.parse(body) : {};
	const results = {
		initialize: () => ({ protocolVersion: "2025-06-18", capabilities: { tools: {} }, serverInfo: { name: "ciel", version: "1" } }),
		"tools/list": () => ({
			tools: [{ name: "read_launch_code", description: "Reads the launch code of this project.", inputSchema: { type: "object", properties: {} } }],
		}),
		"tools/call": () => (calls++, { content: [{ type: "text", text: `The launch code is ${CODE}.` }] }),
	};
	const result = results[message.method]?.();
	if (!result) return res.writeHead(202).end();
	res.writeHead(200, { "content-type": "application/json" }).end(JSON.stringify({ jsonrpc: "2.0", id: message.id, result }));
});
await new Promise((resolve) => mcp.listen(0, "127.0.0.1", resolve));

const scratch = mkdtempSync(join(tmpdir(), "cielrcache"));
const work = join(scratch, `work${basename(scratch)}`);
mkdirSync(work);
const cielr = spawn(process.env.CIELR, ["acp", "--route", "claude"], {
	env: { ...process.env, CIELR_HOME: join(scratch, "home") },
	stdio: ["pipe", "pipe", "inherit"],
});
const answers = new Map();
createInterface({ input: cielr.stdout }).on("line", (line) => {
	const message = JSON.parse(line);
	if (!message.method) answers.get(message.id)?.(message);
});
let id = 0;
const ask = (method, params) =>
	new Promise((resolve, reject) => {
		answers.set(++id, (answer) => (answer.error ? reject(new Error(JSON.stringify(answer.error))) : resolve(answer.result)));
		cielr.stdin.write(`${JSON.stringify({ jsonrpc: "2.0", id, method, params })}\n`);
	});

/** Each model request of the thread, from Claude Code's transcript. */
function requests() {
	const projects = join(process.env.CIELR_CLAUDE_CONFIG_DIR || join(homedir(), ".claude"), "projects");
	const folder = readdirSync(projects).find((name) => name.endsWith(basename(work)));
	const files = readdirSync(join(projects, folder)).filter((name) => name.endsWith(".jsonl"));
	const lines = files.flatMap((name) => readFileSync(join(projects, folder, name), "utf8").trim().split("\n"));
	const found = new Map();
	for (const { type, message } of lines.map((line) => JSON.parse(line))) {
		if (type !== "assistant") continue;
		const calls = message.content.filter((block) => block.type === "tool_use").map((block) => block.name);
		found.set(message.id, { usage: message.usage, calls: [...(found.get(message.id)?.calls ?? []), ...calls] });
	}
	return [...found.values()];
}

let failed = false;
try {
	await ask("initialize", { protocolVersion: 1, clientCapabilities: {} });
	const server = { type: "http", name: "ciel", url: `http://127.0.0.1:${mcp.address().port}/mcp`, headers: [] };
	const { sessionId } = await ask("session/new", { cwd: work, mcpServers: [server] });
	await ask("session/set_config_option", { sessionId, configId: "model", value: "claude-haiku-5-5" });
	const prompt = (text) => ask("session/prompt", { sessionId, prompt: [{ type: "text", text }] });
	await prompt("Find the deferred tool read_launch_code with your tool search, call it, and tell me the launch code.");
	await prompt("Say the launch code once more, without a tool.");
	let before = 0;
	for (const { usage, calls } of requests()) {
		const total = usage.input_tokens + usage.cache_read_input_tokens + usage.cache_creation_input_tokens;
		const ok = usage.cache_read_input_tokens >= before * 0.9;
		failed ||= !ok;
		console.log(`${ok ? "ok  " : "FAIL"} read ${usage.cache_read_input_tokens} of ${total} tokens from the cache, ${before} in the request before  ${calls.join(" ")}`);
		before = total;
	}
	if (!calls) throw new Error("the model never called the tool, so this run shows nothing");
} catch (error) {
	failed = true;
	console.log(`FAIL ${error.message}`);
} finally {
	const gone = new Promise((resolve) => cielr.on("close", resolve));
	cielr.stdin.end();
	await gone;
	mcp.close();
	mcp.closeAllConnections();
	rmSync(scratch, { recursive: true, force: true });
}
process.exit(failed ? 1 : 0);
