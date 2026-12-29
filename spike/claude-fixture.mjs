// Run the unmodified CLI with a Node child on its real stdio pipes, including process exits and kills.
import childProcess from "node:child_process";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { syncBuiltinESMExports } from "node:module";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { setTimeout as sleep } from "node:timers/promises";

const scenario = process.env.SCENARIO;
if (process.argv[2] !== "--child") {
	const { spawn } = childProcess;
	childProcess.spawn = (_, args, options) => spawn(process.execPath, [import.meta.filename, "--child", ...args], {
		...options, windowsHide: true, env: { ...options.env, SCENARIO: scenario },
	});
	syncBuiltinESMExports();
	process.env.CLAUDE_BIN = "fixture";
	await import("./claude-persistent.mjs");
}

const flag = (name) => process.argv.includes(name) ? process.argv[process.argv.indexOf(name) + 1] : undefined;
const resume = flag("--resume");
const session = flag("--session-id");
const folder = join(process.env.HOME, ".claude", "projects", "fixture");
mkdirSync(folder, { recursive: true });
const file = (id) => join(folder, `${id}.jsonl`);
const history = resume && existsSync(file(resume)) ? JSON.parse(readFileSync(file(resume))) : [];
function exit(reason, code = 1) {
	process.stderr.write(reason);
	process.exit(code);
}
if (resume?.endsWith("000000000000")) {
	if (scenario === "wrong-exit") exit("No conversation found", 7);
	if (scenario === "wrong-error") exit("configuration error");
	if (scenario === "slow-exit") await sleep(2500);
	exit("No conversation found");
}
if (resume && scenario === "missing-early" && resume.endsWith("111111111111")) exit("No conversation found");
if (resume && scenario === "missing-fork" && resume.endsWith("444444444444")) exit("No conversation found");
if (resume && scenario === "missing-id" && !resume.endsWith(".jsonl")) exit("No conversation found");
if (session && existsSync(file(session)) && scenario !== "reuse") exit("Session ID is already in use");

const send = (...events) => process.stdout.write(events.map((event) => JSON.stringify(event) + "\n").join(""));
const success = { type: "result", subtype: "success" };
const interrupted = { type: "result", subtype: "error_during_execution" };
const mcp = (method, params) => ({ type: "control_request", request_id: "rpc", request: { subtype: "mcp_message", message: { id: 1, method, params } } });
const call = (id, name = "bash") => mcp("tools/call", { name, _meta: { "claudecode/toolUseId": id } });
const user = (content) => ({ role: "user", content });
const status = (status, compact_result) => ({ type: "system", subtype: "status", status, compact_result });
const steps = [status("compacting"), status(null, "success"), { type: "system", subtype: "compact_boundary" }];
const tools = ["bash", "read"].map((name) => ({ name: "mcp__cielr__" + name, input_schema: { type: "object" } }));

let effort = flag("--effort");
async function request(messages, list = tools) {
	const res = await fetch(process.env.ANTHROPIC_BASE_URL + "/v1/messages", {
		method: "POST", body: JSON.stringify({ messages, tools: list, system: "SYSTEM_PROMPT_MARKER", output_config: { effort } }),
	});
	return (await res.text()).split("\n").filter((line) => line.startsWith("data: "))
		.map((line) => JSON.parse(line.slice(6))).filter((event) => event.type === "content_block_start");
}

async function search(prompt) {
	const name = "mcp__cielr__ciel_tool_7";
	const list = [...tools, { name: "ToolSearch" }];
	if (scenario === "missing-read") list.splice(1, 1);
	const messages = [user(name + "\n" + prompt)];
	const [{ content_block }] = await request(messages, list);
	const reference = { type: "tool_reference", tool_name: name };
	const result = { type: "tool_result", tool_use_id: scenario === "wrong-id" ? "wrong" : content_block.id,
		is_error: scenario === "error", content: scenario === "no-reference" ? [] : [reference] };
	messages.push({ role: "assistant", content: [content_block] }, user([result]));
	if (scenario !== "no-schema") list.push({ name, defer_loading: true, input_schema: { type: "object", properties: { arg: { type: "string" } } } });
	if (scenario === "changed") list[0].description = "changed";
	const [next] = await request(messages, list);
	if (next.content_block.type === "tool_use") {
		if (scenario !== "search") exit("unexpected dispatch");
		send(call(next.content_block.id, "ciel_tool_7"));
	} else send(success);
}

async function split(stream, text) {
	for (const byte of Buffer.from(text)) {
		stream.write(Buffer.of(byte));
		await sleep(2);
	}
}

let basic;
let held = false;
for await (const line of createInterface({ input: process.stdin })) {
	const frame = JSON.parse(line);
	if (frame.type === "control_request") {
		const ack = { type: "control_response", response: { request_id: frame.request_id, subtype: "success", response: { models: [{}] } } };
		if (frame.request.subtype === "initialize") {
			if (scenario === "malformed") process.stdout.write("{bad}\n");
			else if (scenario === "incomplete") send({ type: "user" });
			else if (scenario === "utf8") {
				await split(process.stdout, JSON.stringify({ type: "user", message: user("é🧰") }) + "\n");
				await split(process.stderr, "exit é🧰");
				process.exit(1);
			} else send(ack, { type: "system", subtype: "init" });
		} else if (frame.request.subtype === "apply_flag_settings") {
			effort = frame.request.settings.effortLevel;
			send(ack);
		} else {
			held = false;
			const pair = scenario.startsWith("reverse") ? [interrupted, ack] : [ack, interrupted];
			if (!basic) send(mcp("notifications/cancelled", { requestId: 1 }));
			if (scenario.endsWith("split")) {
				send(pair.shift());
				await sleep(30);
			}
			send(...pair);
		}
		continue;
	}
	if (frame.type === "control_response") {
		if (basic?.length) send(call(basic.shift()));
		else if (basic) {
			await request([user([{ type: "tool_result" }])]);
			send(success);
		} else if (held) exit("tool returned before interrupt");
		else if (scenario === "search") send(success);
		continue;
	}
	const prompt = frame.message.content[0].text;
	const echo = { ...frame, isReplay: true };
	if (session || resume) {
		if (resume && scenario === "stale") send(interrupted);
		else if (resume && scenario === "no-request") send(success);
		else {
			const messages = [...(scenario === "empty" ? [] : history), user(prompt)];
			writeFileSync(file(session ?? resume), JSON.stringify(messages));
			writeFileSync(file("unrelated"), "extra");
			if (resume && session && scenario === "mutate") writeFileSync(file(resume), "changed");
			if (prompt.includes("RUN_TOOL")) send(call("toolu_a"));
			else {
				await request(messages);
				send(success);
			}
		}
	} else if (prompt.startsWith("SEARCH_TOOL")) await search(prompt);
	else if (prompt.startsWith("RUN_TOOL")) {
		held = !scenario.startsWith("basic");
		if (scenario === "silent") continue;
		if (scenario === "exit") exit("early exit");
		if (scenario === "early") send(interrupted);
		else if (scenario.startsWith("basic")) {
			if (scenario === "basic-delay") await sleep(1100);
			const blocks = await request([user(prompt)]);
			send(...blocks.map((event) => ({ type: "stream_event", event })));
			basic = blocks.slice(1).map((block) => block.content_block.id);
			if (scenario === "basic-swap") basic.reverse();
			if (scenario === "basic-duplicate") basic[1] = basic[0];
			send(call(basic.shift()));
		} else send(call("toolu_a"));
	} else if (prompt.startsWith("SLOW")) send({ type: "stream_event", event: { type: "content_block_start" } });
	else if (prompt === "STEERED mid-tool") {
		held = false;
		await request([user(prompt)]);
		send(...(scenario === "reversed" ? [success, echo] : [echo, success]));
	} else if (prompt === "LATE steer") {
		if (scenario === "before") send(echo, success, success);
		else if (scenario === "after") send(success, success, echo);
		else send(success, echo, success);
	} else {
		const messages = [user(prompt)];
		if (prompt === "after compact") messages.unshift(user("continued from a previous conversation"));
		if (scenario.startsWith("basic")) messages.unshift(user("1"), user("2"), user("3"));
		await request(messages);
		if (prompt === "/compact") {
			if (scenario === "wrong-order") steps.reverse();
			if (scenario === "wrong-status") steps[1].status = "requesting";
			if (scenario !== "stale-compact") send(...steps);
		} else {
			if (prompt === "remember BETA" && scenario === "stale-compact") send(...steps);
			send(status("requesting"), echo);
		}
		send(success);
	}
}
