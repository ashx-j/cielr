"""Tests of the judge's decisions with made-up measurements: python3 -B scripts/judge/test_judge.py"""

import copy
import os
import random
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import build
import diff
import judge
import run
import tree
import verdict
from verdict import NoVerdict

NUMBERS = {
    "memory": 35, "cpu_ms": 290, "idle.pss_mib_s": 5, "idle.request_bytes": 33000, "hidden_mib": 0.3,
    "initialize_ms": 8, "resume_ms": 5, "text_to_update_ms": 0.2, "tool_to_request_ms": 1.4, "slowest.initialize_ms": 12,
    "resume.loaded_own_mib": 1.7, "resume.binary_mib": 4.7, "resume.request_peak_own_mib": 2.2,
    "short.prompt_tokens": 600, "short.front_tokens": 2400,
}
HOLD = {f"{name}.60s.{number}": value for name in ("idle", "short", "resume")
        for number, value in [("idle_own_mib", 0.9), ("binary_mib", 4.7), ("idle_switches", 0)]}
ALLOWED = {name: verdict.TIME_LIMIT if verdict.is_time(name) else verdict.HIDDEN_SLACK[name] if name.startswith("hidden_") else 1.5
           for name in {**NUMBERS, **HOLD} if not name.startswith("slowest.")}
REFERENCE = {"needs": {"memory": 1, "cpu_ms": 3.6}, "allowed": ALLOWED, "held": {}, "accepted": []}


def measured(candidate={}, main={}, noise=0.0, rounds=5):
    """A measurement whose binaries differ from NUMBERS by these percents, or by a function of the
    round, and in time by `noise` percent up and down."""
    def binary(changes):
        def value(name, number, round):
            change = changes.get(name, 0)
            change = change(round) if callable(change) else change
            return number * (1 + change / 100)
        made = [{name: value(name, number, round) for name, number in NUMBERS.items()} | {
            "short.front": [{"system": "a", "messages and tool results": "b"} for _ in range(3)]} for round in range(rounds)]
        return {"rounds": made, "hold": [{name: value(name, number, 0) for name, number in HOLD.items()}]}
    results = [binary(main), binary(candidate), binary({})]
    for round, numbers in enumerate(results[1]["rounds"]):
        numbers["resume_ms"] *= 1 + (noise if round % 2 else -noise) / 100
    return results


def decide(*measurements, reference=REFERENCE, climb=True):
    left = iter(measurements)
    _, reasons, held = verdict.decide(lambda: next(left), reference, climb)
    return reasons, held


class Decisions(unittest.TestCase):
    def rejected(self, why, *measurements, **options):
        reasons, held = decide(*measurements, **options)
        self.assertIn(why, "\n".join(reasons))
        self.assertEqual(held, {})

    def test_the_same_code_is_no_gain(self):
        self.rejected("does not save enough", measured())

    def test_a_memory_gain_found_twice_is_kept_and_held(self):
        gain = measured({"memory": -3})
        reasons, held = decide(gain, gain)
        self.assertEqual(reasons, [])
        self.assertAlmostEqual(held["memory"], 0.97)

    def test_a_gain_found_once_is_not_kept(self):
        self.rejected("on a second seed: it does not save enough", measured({"memory": -3}), measured({"memory": -0.5}))

    def test_different_gains_in_the_2_measurements_are_not_kept(self):
        self.rejected("different gains", measured({"memory": -3}), measured({"cpu_ms": -5}))

    def test_the_second_measurement_passes_the_limits_by_itself(self):
        grown = measured({"memory": -2, "idle.request_bytes": 1.8})
        self.rejected("on a second seed: idle.request_bytes", measured({"memory": -2}), grown)

    def test_a_cpu_gain_needs_memory_not_to_grow(self):
        gain = measured({"cpu_ms": -5})
        self.assertEqual(decide(gain, gain)[0], [])
        gain = measured({"cpu_ms": -5, "memory": 0.1})
        self.rejected("memory grew by 0.10%", gain, gain)

    def test_a_kept_gain_cannot_be_spent(self):
        reference = {**REFERENCE, "held": {"memory": 0.97}}
        main = {"memory": -3}
        spent = measured({"memory": -1.6, "cpu_ms": -5}, main)
        self.rejected("memory is -1.6%", spent, reference=reference)
        self.rejected("memory is -1.6%", spent, reference=reference, climb=False)
        self.assertEqual(decide(measured({"memory": -2.5}, main), reference=reference, climb=False)[0], [])

    def test_one_other_answer_in_any_run_is_a_rejection(self):
        for round, run, part in (0, 0, "system"), (4, 2, "messages and tool results"):
            other = measured({"memory": -3})
            other[1]["rounds"][round]["short.front"][run][part] = "c"
            self.rejected(part, other)
            self.rejected(part, measured({"memory": -3}), other)
            self.assertEqual(decide(other, climb=False)[0], [])

    def test_a_time_may_grow_by_a_quarter(self):
        self.assertEqual(decide(measured({"resume_ms": 24}), climb=False)[0], [])
        self.rejected("resume_ms is +26.0%", measured({"resume_ms": 26}), climb=False)

    def test_a_noisy_time_is_measured_again_and_then_gives_no_verdict(self):
        noisy, calm = measured(noise=20), measured()
        self.assertEqual(decide(noisy, calm, calm, climb=False)[0], [])
        with self.assertRaisesRegex(NoVerdict, "resume_ms"):
            decide(measured(noise=60), measured(noise=60), climb=False)

    def test_an_extra_measurement_that_stopped_early_is_no_gain(self):
        gain, lost = {"memory": -3, "cpu_ms": 0}, measured({"memory": 3}, rounds=3)
        for result in lost:
            result["hold"] = []
        self.rejected("does not save enough: memory by -3.00%", measured(gain, noise=20), lost)
        self.rejected("does not save enough", measured(gain, noise=20), measured({"memory": 3}))

    def test_a_tenth_of_a_mib_moved_into_a_file_is_a_rejection(self):
        self.rejected("hidden_mib is +0.1", measured({"memory": -3, "hidden_mib": 30}))
        self.assertEqual(verdict.noise([measured()] * 2, 5)["allowed"]["hidden_mib"], 0.05)

    def test_a_missed_budget_is_a_rejection_unless_main_misses_it(self):
        reference = {**REFERENCE, "allowed": {**ALLOWED, "short.prompt_tokens": 1000}}
        self.rejected("budget missed: base system prompt", measured({"short.prompt_tokens": 200}), reference=reference, climb=False)
        both = measured({"short.prompt_tokens": 200}, {"short.prompt_tokens": 200})
        self.assertEqual(decide(both, reference=reference, climb=False)[0], [])

    def test_a_main_that_outgrew_the_reference_gives_no_verdict_but_for_what_only_the_candidate_breaks(self):
        with self.assertRaisesRegex(NoVerdict, "main itself grew"):
            decide(measured({"idle.pss_mib_s": 9}, {"idle.pss_mib_s": 9}), climb=False)
        self.rejected("hidden_mib", measured({"idle.pss_mib_s": 9, "hidden_mib": 200}, {"idle.pss_mib_s": 9}), climb=False)


class Noise(unittest.TestCase):
    def test_noise_sets_needs_and_replay_finds_planted_gains(self):
        rng = random.Random(1)
        batches = []
        for _ in range(6):
            batch = measured()
            for result in batch:
                for round in result["rounds"]:
                    round["memory"] *= rng.gauss(1, 0.005)
            batches.append(batch)
        reference = verdict.noise(batches, 5)
        self.assertEqual(reference["allowed"]["resume_ms"], verdict.TIME_LIMIT)
        self.assertGreater(reference["needs"]["memory"], 0.5)
        self.assertEqual(verdict.replay(batches, reference, 0)["KEEP"], 0)
        self.assertGreater(verdict.replay(batches, reference, 3)["KEEP"], 150)

    def test_a_looser_reference_is_named(self):
        old = {**REFERENCE, "numbers": NUMBERS}
        new = copy.deepcopy(old)
        new["needs"]["memory"], new["allowed"]["memory"] = 0.5, 9
        self.assertEqual(len([*verdict.looser(old, new)]), 2)
        self.assertEqual([*verdict.looser(old, old)], [])


class Fake(diff.Repo):
    """A repo whose commits are given as their files. `main` is its first-parent history."""

    def __init__(self, **commits):
        self.commits = commits

    def files(self, commit):
        return self.commits[commit]

    def text(self, commit, path):
        return self.commits[commit].get(path, "")

    def git(self, command, *arguments):
        if command == "rev-list":
            since, until = arguments[-1].split("..")
            names = [*self.commits]
            return "\n".join(names[names.index(since) + 1:names.index(until) + 1])
        if command == "diff":
            before, after = (self.commits[name] for name in arguments[1:3])
            return "\n".join(f"+++ b/{path}\n+{text}" for path, text in after.items() if before.get(path) != text)
        return "#[cfg(test)]\nmod tests;"


class Changes(unittest.TestCase):
    BASE = {"src/a.rs": "a", "src/limits.rs": "1", "src/tests.rs": "t", "scripts/judge/run.py": "r", "scripts/zig-cc": "z",
            "Cargo.toml": '[dependencies]\nrustls = { version = "=1.0.0", features = ["tls12"] }\n', "Cargo.lock": "l"}

    def changes(self, path, text):
        repo = Fake(base=self.BASE, new={**self.BASE, path: text})
        return [[*find(repo, "base", "new")] for find in (diff.build_changes, diff.review_changes, diff.for_the_reader)]

    def test_what_a_reviewer_must_read_is_named(self):
        self.assertEqual(self.changes("src/a.rs", "b"), [[], [], []])
        for path in "src/limits.rs", "src/tests.rs", "scripts/judge/run.py", "Cargo.lock":
            built, review, _ = self.changes(path, "new")
            self.assertEqual((built, len(review)), ([], 1), path)
        self.assertEqual(self.changes("Cargo.toml", '[dependencies]\nrustls = "=1.0.0"\n')[1],
                         ["[dependencies] in Cargo.toml changed"])
        self.assertEqual([len(found) for found in self.changes("scripts/zig-cc", "new")], [1, 0, 0])

    def test_ways_to_recognise_the_fake_build_are_shown(self):
        for line in 'if provider_url("x") != "x" {', 'Endpoints::of_build()', 'api_url(api)', '"/proc/self/cgroup"', \
                'env!("PATH")', 'cfg!(target_env = "musl")':
            self.assertEqual(len(self.changes("src/a.rs", line)[2]), 1, line)

    def test_a_kept_gain_is_found_after_other_commits_landed(self):
        repo = Fake(reference={"a": "1"}, kept={"a": "2"}, other={"a": "2", "b": "1"})
        keys = judge.keys_since(repo, {"commit": "reference"}, "other")
        self.assertEqual(keys, {diff.source_key(repo, "kept"), diff.source_key(repo, "other")})
        self.assertEqual(judge.keys_since(repo, {"commit": "kept"}, "other"), {diff.source_key(repo, "other")})


class Memory(unittest.TestCase):
    def test_a_sampler_that_crashed_fails_the_run(self):
        sampler = tree.Sampler(os.getpid(), ())
        with mock.patch.object(tree, "memory", side_effect=KeyError("Pss")):
            sampler.start()
            sampler.join(5)
        with self.assertRaises(KeyError):
            sampler.stop()

    def test_a_window_without_samples_fails_the_run(self):
        sampler = tree.Sampler(os.getpid(), ())
        sampler.samples = [(1, 5, 2), (2, 5, 3)]
        self.assertEqual((sampler.own(0, 3), sampler.mib_seconds(0, 3)), ([2, 3], 15))
        for read in sampler.own, sampler.mib_seconds:
            with self.assertRaises(tree.Unreadable):
                read(3, 4)

    def test_a_child_of_an_idle_neighbour_fails_the_run(self):
        with subprocess.Popen(["sh", "-c", "echo; read _"], stdin=subprocess.PIPE, stdout=subprocess.PIPE) as alone, \
                subprocess.Popen(["sh", "-c", "sleep 9 & echo; wait"], stdout=subprocess.PIPE, start_new_session=True) as parent:
            alone.stdout.readline(), parent.stdout.readline()
            run.childless({alone.pid})
            with self.assertRaisesRegex(ValueError, "beside the measured one"):
                run.childless({alone.pid, parent.pid})
            os.killpg(parent.pid, 9)
            alone.stdin.close()


class Answers(unittest.TestCase):
    def shown(self, folder, session, *turns, **more):
        answers = [["session/new", {"sessionId": session, "cwd": f"{folder}/work", **more}]]
        for turn in turns:
            answers += [[{}, {"agent_message_chunk": "Hi."}, {"usage_update": {"turnId": turn}}],
                        ["session/prompt", {"stopReason": "end_turn", "_meta": {"cielr": {"turnId": turn}}}]]
        return run.without_ids(answers, folder, session, run.turn_ids(answers))

    def test_only_random_ids_may_differ_between_answers(self):
        self.assertEqual(self.shown("/tmp/a", "s-1", "t-1", "t-2"), self.shown("/tmp/b", "s-2", "t-3", "t-4"))
        self.assertNotEqual(self.shown("/tmp/a", "s-1", "t-1", "t-2"), self.shown("/tmp/b", "s-2", "t-3", "t-3"))
        self.assertNotEqual(self.shown("/tmp/a", "s-1", "t-1", configOptions=[]), self.shown("/tmp/a", "s-1", "t-1"))


class Builds(unittest.TestCase):
    def test_a_kept_binary_is_built_again_for_another_zig(self):
        with tempfile.TemporaryDirectory() as folder:
            bin = Path(folder, "bin")
            bin.mkdir()

            def built(*_):
                (bin / "new").touch()
                return mock.Mock(measured_binary=lambda: bin / "new")
            with mock.patch.object(build, "CACHE", Path(folder)), mock.patch.object(build, "Commit", side_effect=built) as commit:
                for version in "1", "1", "2":
                    with mock.patch.object(build, "zig_version", return_value=version):
                        build.kept_binary("main", "c", "key")
            self.assertEqual(commit.call_count, 2)
            self.assertEqual([path.name for path in bin.iterdir()], ["main-key-zig-2"])


class TestCode(unittest.TestCase):
    def test_only_a_change_that_depends_on_test_counts(self):
        code = ("fn a() {\n    one();\n    #[cfg(test)]\n    saw(\n        1,\n    );\n    two();\n}\n\n"
                "#[cfg(test)]\nmod tests {\n    const A: &str = r\"\n}\n\";\n}\n")
        self.assertEqual(diff.test_code(code), diff.test_code(code.replace("one", "three").replace("two", "four")))
        for old, new in ("        1,", "        2,"), ("saw(", "seen("), ('\n";', '\n ";'), ("    #[cfg(test)]\n", ""):
            self.assertNotEqual(diff.test_code(code), diff.test_code(code.replace(old, new)))


if __name__ == "__main__":
    unittest.main()
