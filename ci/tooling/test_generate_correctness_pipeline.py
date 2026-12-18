import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

try:
    import yaml
except ModuleNotFoundError:  # pragma: no cover - PyYAML is installed in CI.
    yaml = None

sys.path.insert(0, str(Path(__file__).resolve().parent))
import generate_correctness_pipeline as generator  # noqa: E402


SCRIPT = Path(__file__).with_name("generate_correctness_pipeline.py")


def make_list_payload(linux_names=(), kind_names=(), extra=None):
    payload = {}
    for name in linux_names:
        payload[name] = {"suite": "correctness", "runtime": "linux", "timeout": {"secs": 300, "nanos": 0}}
    for name in kind_names:
        payload[name] = {
            "suite": "correctness",
            "runtime": "kubernetes_in_docker",
            "timeout": {"secs": 720, "nanos": 0},
        }
    if extra:
        payload.update(extra)
    return json.dumps(payload)


def parse_generated_yaml(text):
    """Parses emitted child-pipeline YAML using PyYAML when present, or a strict fallback parser."""
    if yaml is not None:
        return yaml.safe_load(text)

    # Strict fallback for local environments without PyYAML.
    doc = {}
    current_section = None
    current_job = None
    in_variables = False
    for raw_line in text.splitlines():
        if not raw_line.strip():
            continue
        if not raw_line.startswith(" "):
            key = raw_line.rstrip(":")
            if key in ("include", "stages"):
                doc[key] = []
                current_section = key
                current_job = None
                in_variables = False
            else:
                doc[key] = {}
                current_job = doc[key]
                current_section = None
                in_variables = False
        elif current_section == "include":
            _, val = raw_line.strip().split(": ", 1)
            doc["include"].append({"local": val})
        elif current_section == "stages":
            doc["stages"].append(raw_line.strip().removeprefix("- "))
        elif current_job is not None:
            stripped = raw_line.strip()
            if raw_line.startswith("  ") and not raw_line.startswith("    "):
                if stripped == "variables:":
                    current_job["variables"] = {}
                    in_variables = True
                else:
                    key, val = stripped.split(": ", 1)
                    current_job[key] = val
                    in_variables = False
            elif in_variables and raw_line.startswith("    "):
                key, val = stripped.split(": ", 1)
                current_job["variables"][key] = json.loads(val)
            else:
                raise AssertionError(f"Unexpected YAML line: {raw_line!r}")
    return doc


class GenerateCorrectnessPipelineTest(unittest.TestCase):
    def run_cli(self, payload, *args, env=None):
        run_env = dict(os.environ)
        run_env.pop("CORRECTNESS_LINUX_SHARDS", None)
        run_env.pop("CORRECTNESS_KIND_SHARDS", None)
        if env:
            run_env.update(env)
        return subprocess.run(
            [sys.executable, str(SCRIPT), *args],
            input=payload,
            capture_output=True,
            text=True,
            env=run_env,
        )

    def test_round_robin_balance_matches_expected_90_linux_and_9_kind_distribution(self):
        linux_cases = [f"linux-case-{i:02d}" for i in range(90)]
        kind_cases = [f"kind-case-{i:02d}" for i in range(9)]
        result = self.run_cli(make_list_payload(linux_cases, kind_cases))
        self.assertEqual(result.returncode, 0, result.stderr)

        parsed = parse_generated_yaml(result.stdout)
        self.assertEqual(parsed["include"], [{"local": ".gitlab/correctness-mixins.yml"}])
        self.assertEqual(parsed["stages"], ["test"])

        jobs = {k: v for k, v in parsed.items() if k not in ("include", "stages")}
        expected_linux_jobs = [f"test-correctness-linux-{i:02d}" for i in range(1, 11)]
        expected_kind_jobs = ["test-correctness-kind-01", "test-correctness-kind-02"]
        self.assertEqual(list(jobs.keys()), expected_linux_jobs + expected_kind_jobs)

        seen_linux = []
        for idx, job_name in enumerate(expected_linux_jobs, start=1):
            job = jobs[job_name]
            self.assertEqual(job["extends"], ".test-correctness-definition")
            self.assertEqual(job["variables"]["CORRECTNESS_SHARD_NAME"], f"linux-{idx:02d}")
            shard_cases = job["variables"]["CORRECTNESS_TEST_CASES"].split(",")
            self.assertEqual(len(shard_cases), 9)
            self.assertEqual(shard_cases, linux_cases[idx - 1 :: 10])
            seen_linux.extend(shard_cases)
        self.assertEqual(sorted(seen_linux), linux_cases)

        seen_kind = []
        for idx, job_name in enumerate(expected_kind_jobs, start=1):
            job = jobs[job_name]
            self.assertEqual(job["extends"], ".test-correctness-kind-definition")
            self.assertEqual(job["variables"]["CORRECTNESS_SHARD_NAME"], f"kind-{idx:02d}")
            shard_cases = job["variables"]["CORRECTNESS_TEST_CASES"].split(",")
            self.assertEqual(shard_cases, kind_cases[idx - 1 :: 2])
            seen_kind.extend(shard_cases)
        self.assertEqual(len(jobs["test-correctness-kind-01"]["variables"]["CORRECTNESS_TEST_CASES"].split(",")), 5)
        self.assertEqual(len(jobs["test-correctness-kind-02"]["variables"]["CORRECTNESS_TEST_CASES"].split(",")), 4)
        self.assertEqual(sorted(seen_kind), kind_cases)

    def test_round_robin_balance_differs_by_at_most_one(self):
        cases = [f"case-{i:02d}" for i in range(23)]
        shards = generator.shard_cases(cases, 10)
        self.assertEqual(len(shards), 10)
        lengths = [len(shard) for shard in shards]
        self.assertEqual(lengths, [3, 3, 3, 2, 2, 2, 2, 2, 2, 2])
        self.assertLessEqual(max(lengths) - min(lengths), 1)
        self.assertEqual(sorted(case for shard in shards for case in shard), cases)

    def test_output_is_deterministic_regardless_of_input_order(self):
        linux_cases = ["z-case", "a-case", "m-case", "b-case", "k-case"]
        kind_cases = ["kind-z", "kind-a", "kind-m"]

        first = self.run_cli(make_list_payload(linux_cases, kind_cases))
        second = self.run_cli(make_list_payload(list(reversed(linux_cases)), list(reversed(kind_cases))))

        self.assertEqual(first.returncode, 0, first.stderr)
        self.assertEqual(second.returncode, 0, second.stderr)
        self.assertEqual(first.stdout, second.stdout)

    def test_fewer_cases_than_shards_caps_job_count(self):
        result = self.run_cli(make_list_payload(["c-linux", "a-linux", "b-linux"], ["only-kind"]))
        self.assertEqual(result.returncode, 0, result.stderr)

        parsed = parse_generated_yaml(result.stdout)
        jobs = {k: v for k, v in parsed.items() if k not in ("include", "stages")}
        self.assertEqual(
            list(jobs.keys()),
            [
                "test-correctness-linux-01",
                "test-correctness-linux-02",
                "test-correctness-linux-03",
                "test-correctness-kind-01",
            ],
        )
        self.assertEqual(jobs["test-correctness-linux-01"]["variables"]["CORRECTNESS_TEST_CASES"], "a-linux")
        self.assertEqual(jobs["test-correctness-linux-02"]["variables"]["CORRECTNESS_TEST_CASES"], "b-linux")
        self.assertEqual(jobs["test-correctness-linux-03"]["variables"]["CORRECTNESS_TEST_CASES"], "c-linux")
        self.assertEqual(jobs["test-correctness-kind-01"]["variables"]["CORRECTNESS_TEST_CASES"], "only-kind")

    def test_single_runtime_present_emits_only_that_runtime(self):
        linux_only = self.run_cli(make_list_payload(["case-a", "case-b"], []))
        self.assertEqual(linux_only.returncode, 0, linux_only.stderr)
        parsed = parse_generated_yaml(linux_only.stdout)
        jobs = [k for k in parsed if k not in ("include", "stages")]
        self.assertEqual(jobs, ["test-correctness-linux-01", "test-correctness-linux-02"])

        kind_only = self.run_cli(make_list_payload([], ["kind-a"]))
        self.assertEqual(kind_only.returncode, 0, kind_only.stderr)
        parsed = parse_generated_yaml(kind_only.stdout)
        jobs = [k for k in parsed if k not in ("include", "stages")]
        self.assertEqual(jobs, ["test-correctness-kind-01"])

    def test_env_and_cli_shard_overrides(self):
        payload = make_list_payload([f"l-{i:02d}" for i in range(6)], [f"k-{i:02d}" for i in range(4)])

        env_result = self.run_cli(payload, env={"CORRECTNESS_LINUX_SHARDS": "3", "CORRECTNESS_KIND_SHARDS": "4"})
        self.assertEqual(env_result.returncode, 0, env_result.stderr)
        parsed_env = parse_generated_yaml(env_result.stdout)
        jobs_env = [k for k in parsed_env if k not in ("include", "stages")]
        self.assertEqual(
            jobs_env,
            [
                "test-correctness-linux-01",
                "test-correctness-linux-02",
                "test-correctness-linux-03",
                "test-correctness-kind-01",
                "test-correctness-kind-02",
                "test-correctness-kind-03",
                "test-correctness-kind-04",
            ],
        )

        # CLI flags take precedence over environment variables.
        cli_result = self.run_cli(
            payload,
            "--linux-shards",
            "2",
            "--kind-shards",
            "1",
            env={"CORRECTNESS_LINUX_SHARDS": "5", "CORRECTNESS_KIND_SHARDS": "5"},
        )
        self.assertEqual(cli_result.returncode, 0, cli_result.stderr)
        parsed_cli = parse_generated_yaml(cli_result.stdout)
        jobs_cli = [k for k in parsed_cli if k not in ("include", "stages")]
        self.assertEqual(
            jobs_cli,
            [
                "test-correctness-linux-01",
                "test-correctness-linux-02",
                "test-correctness-kind-01",
            ],
        )

    def test_reads_input_from_file_argument(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "cases.json"
            path.write_text(make_list_payload(["alpha", "beta"]), encoding="utf-8")
            result = self.run_cli("", str(path))
            self.assertEqual(result.returncode, 0, result.stderr)
            parsed = parse_generated_yaml(result.stdout)
            self.assertIn("test-correctness-linux-01", parsed)
            self.assertIn("test-correctness-linux-02", parsed)

    def test_case_names_with_slashes_are_preserved(self):
        result = self.run_cli(make_list_payload(["group/case-a", "group/case-b"]))
        self.assertEqual(result.returncode, 0, result.stderr)
        parsed = parse_generated_yaml(result.stdout)
        self.assertEqual(
            parsed["test-correctness-linux-01"]["variables"]["CORRECTNESS_TEST_CASES"],
            "group/case-a",
        )
        self.assertEqual(
            parsed["test-correctness-linux-02"]["variables"]["CORRECTNESS_TEST_CASES"],
            "group/case-b",
        )

    def test_unknown_runtime_fails_loudly(self):
        payload = make_list_payload(
            ["good-case"],
            extra={"bad-case": {"suite": "correctness", "runtime": "windows"}},
        )
        result = self.run_cli(payload)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, "")
        self.assertIn("bad-case", result.stderr)
        self.assertIn("windows", result.stderr)

    def test_empty_and_malformed_inputs_fail_loudly(self):
        for label, payload in (
            ("empty object", "{}"),
            ("empty string", ""),
            ("invalid json", "{"),
            ("json array", "[]"),
            ("missing runtime", json.dumps({"case-a": {"suite": "correctness"}})),
            ("comma in name", make_list_payload(["bad,name"])),
        ):
            with self.subTest(label=label):
                result = self.run_cli(payload)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(result.stdout, "")
                self.assertIn("ERROR:", result.stderr)

    def test_invalid_shard_counts_fail_loudly(self):
        payload = make_list_payload(["case-a"])
        for env_var, bad_value in (
            ("CORRECTNESS_LINUX_SHARDS", "0"),
            ("CORRECTNESS_LINUX_SHARDS", "-2"),
            ("CORRECTNESS_KIND_SHARDS", "not-a-number"),
        ):
            with self.subTest(env_var=env_var, bad_value=bad_value):
                result = self.run_cli(payload, env={env_var: bad_value})
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(result.stdout, "")
                self.assertIn(env_var, result.stderr)

    def test_in_process_main_valid_yaml_output(self):
        payload = make_list_payload(["case-b", "case-a"], ["kind-a"])
        stdout = io.StringIO()
        stderr = io.StringIO()
        code = generator.main(
            argv=[],
            stdin=io.StringIO(payload),
            stdout=stdout,
            stderr=stderr,
            env={},
        )
        self.assertEqual(code, 0, stderr.getvalue())
        parsed = parse_generated_yaml(stdout.getvalue())
        self.assertEqual(parsed["include"], [{"local": ".gitlab/correctness-mixins.yml"}])
        self.assertEqual(parsed["stages"], ["test"])
        self.assertEqual(
            parsed["test-correctness-linux-01"]["variables"],
            {"CORRECTNESS_SHARD_NAME": "linux-01", "CORRECTNESS_TEST_CASES": "case-a"},
        )
        self.assertEqual(
            parsed["test-correctness-linux-02"]["variables"],
            {"CORRECTNESS_SHARD_NAME": "linux-02", "CORRECTNESS_TEST_CASES": "case-b"},
        )
        self.assertEqual(
            parsed["test-correctness-kind-01"]["variables"],
            {"CORRECTNESS_SHARD_NAME": "kind-01", "CORRECTNESS_TEST_CASES": "kind-a"},
        )


if __name__ == "__main__":
    unittest.main()
