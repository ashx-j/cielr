// node --test spike/claude-persistent.test.mjs
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, readdirSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";

function run(modes, scenario, failure, out = "") {
	const script = scenario === "launch" ? "claude-persistent.mjs" : "claude-fixture.mjs";
	const { status, stdout, stderr, error } = spawnSync(process.execPath, [script, ...modes.split(" ")], {
		cwd: import.meta.dirname, encoding: "utf8", timeout: 16_000, windowsHide: true,
		env: { ...process.env, SPIKE_EXTRA_ARGS: "", SPIKE_EXTRA_ENV: "", SPIKE_VERBOSE: "1", SPIKE_OUT: out,
			CLAUDE_BIN: join(import.meta.dirname, "does-not-exist"), SCENARIO: scenario },
	});
	assert.ifError(error);
	assert.equal(status, failure ? 1 : 0, `${scenario}: ${stdout}${stderr}`);
	if (failure) assert.match(stdout, failure);
	return stdout;
}

test("a held call wakes the interrupt and both reply orders work together and apart", () => {
	for (const scenario of ["ack", "reverse", "ack-split", "reverse-split"]) run("cancel-tool", scenario);
	run("cancel-tool", "early", /turn ended before a tool could be held/);
	run("cancel-tool", "exit", /early exit/);
	run("cancel-tool", "silent", /timed out waiting for a tool call/);
});

test("discovery gates dispatch on the reference, result id, schema and unchanged tools", () => {
	run("tool-search", "search");
	for (const scenario of ["wrong-id", "error", "no-reference", "no-schema", "changed", "missing-read"]) {
		assert.doesNotMatch(run("tool-search", scenario, /FAIL ToolSearch returns/), /unexpected dispatch/);
	}
});

test("fresh requests and both exact transcripts matter, extra transcripts do not", () => {
	run("resume", "extra");
	run("resume", "stale", /after resume failed/);
	run("resume", "no-request", /no new request/);
	run("resume", "empty", /lost "GAMMA"/);
	run("resume", "mutate", /FAIL the fork has its own transcript/);
	run("fork-cwd", "missing-id", /No conversation found/);
});

test("restart distinguishes a missing transcript, an unrelated exit and a slow failure", () => {
	run("restart", "normal");
	run("restart", "missing-early");
	run("restart", "wrong-exit", /exited with code 7/);
	run("restart", "wrong-error", /configuration error/);
	run("restart", "slow-exit", /timed out waiting for initialize/);
	run("restart", "reuse", /expected Claude to exit/);
	run("restart", "missing-fork", /No conversation found/);
});

test("echo and compaction order follows frame position within the turn", () => {
	run("steer late-steer compact", "ordered");
	run("steer", "reversed", /FAIL the steer's echo/);
	for (const scenario of ["before", "after"]) run("late-steer", scenario, /FAIL the late steer's echo/);
	for (const scenario of ["wrong-order", "wrong-status", "stale-compact"]) run("compact", scenario, /FAIL \/compact reports/);
});

test("basic measures the request and correlates each streamed id, even with earlier results", () => {
	run("basic", "basic");
	run("basic", "basic-delay", /FAIL first request arrives/);
	for (const scenario of ["basic-swap", "basic-duplicate"]) run("basic", scenario, /FAIL tool calls carry/);
});

test("split UTF-8 survives both pipes, and child errors fail the mode without stopping the run", () => {
	assert.match(run("models", "utf8", /exit é🧰/), /user echo .*é🧰/);
	for (const scenario of ["launch", "malformed", "incomplete"]) {
		assert.match(run("models cancel-tool", scenario, /FAIL models ran to the end/), /FAIL cancel-tool ran to the end/);
	}
});

test("captures survive other modes and repeated invocations", (t) => {
	const out = mkdtempSync(join(tmpdir(), "cielr-requests-"));
	t.after(() => rmSync(out, { recursive: true, force: true }));
	run("effort frame-id effort", "capture", undefined, out);
	assert.deepEqual(readdirSync(out).sort(), [
		"1-effort-request-1.json", "1-effort-request-2.json", "2-frame-id-request-1.json",
		"3-effort-request-1.json", "3-effort-request-2.json",
	]);
});
