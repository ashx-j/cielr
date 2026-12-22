"""Tests of the judge's decisions with made-up measurements: python3 -B scripts/judge/test_judge.py"""

import copy
import random
import unittest

import diff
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
ALLOWED = {name: verdict.TIME_LIMIT if verdict.is_time(name) else 0.5 if name.startswith("hidden_") else 1.5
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


class TestCode(unittest.TestCase):
    def test_only_a_change_that_depends_on_test_counts(self):
        code = ("fn a() {\n    one();\n    #[cfg(test)]\n    saw(\n        1,\n    );\n    two();\n}\n\n"
                "#[cfg(test)]\nmod tests {\n    const A: &str = r\"\n}\n\";\n}\n")
        self.assertEqual(diff.test_code(code), diff.test_code(code.replace("one", "three").replace("two", "four")))
        for old, new in ("        1,", "        2,"), ("saw(", "seen("), ('\n";', '\n ";'), ("    #[cfg(test)]\n", ""):
            self.assertNotEqual(diff.test_code(code), diff.test_code(code.replace(old, new)))


if __name__ == "__main__":
    unittest.main()
