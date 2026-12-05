"""Guard CI and publication gates using parsed workflow dependencies."""

import unittest

import yaml

from tests.fixtures import ROOT


def dependencies(job):
    needs = job.get("needs", [])
    return {needs} if isinstance(needs, str) else set(needs)


class CiWorkflowTests(unittest.TestCase):
    def test_build_only_candidates_cannot_publish_or_restore_channels(self):
        jobs = yaml.safe_load((ROOT / ".github/workflows/release.yml").read_text())["jobs"]
        select = next(step for step in jobs["validate"]["steps"] if step.get("id") == "mode")
        self.assertIn('[[ "$GITHUB_REF" == refs/heads/main ]]', select["run"])
        for job in ("github-release", "pypi-publish", "homebrew-test", "homebrew-publish"):
            condition = jobs[job]["if"]
            values = {
                "github.event_name": "workflow_dispatch",
                "inputs.channel": "build",
                "needs.validate.result": "success",
                "needs.verify.result": "success",
                "needs.restore.result": "skipped",
                "needs.github-release.result": "success",
                "needs.homebrew-test.result": "success",
                "vars.HOMEBREW_TAP_REPOSITORY": "owner/tap",
            }
            expression = condition.replace("!cancelled()", "True")
            for name, value in values.items():
                expression = expression.replace(name, repr(value))
            expression = expression.replace("&&", " and ").replace("||", " or ")
            with self.subTest(job=job):
                self.assertFalse(eval(expression, {"__builtins__": {}}))
        self.assertEqual(jobs["restore"]["if"], "needs.validate.outputs.recovery == 'true'")

    def test_every_ci_job_is_required_by_the_aggregate(self):
        jobs = yaml.safe_load((ROOT / ".github/workflows/ci.yml").read_text())["jobs"]
        gate = jobs["ci"]
        self.assertEqual(gate["if"], "always()")
        self.assertEqual(set(gate["needs"]), set(jobs) - {"ci"})
        self.assertEqual(len(gate["needs"]), len(set(gate["needs"])))

    def test_product_checks_wait_for_benchmarks_but_not_for_a_green_result(self):
        workflows = ROOT / ".github/workflows"
        pipeline = yaml.safe_load((workflows / "pvisor-benchmark.yml").read_text())
        jobs = pipeline["jobs"]
        self.assertEqual(set(jobs["build"]["strategy"]["matrix"]["cohort"]), {"main", "candidate"})
        self.assertEqual(dependencies(jobs["repository-checks"]), set())
        self.assertEqual(dependencies(jobs["build"]), set())
        self.assertEqual(dependencies(jobs["vm-guest"]), {"build"})
        self.assertEqual(dependencies(jobs["compare"]), {"build", "vm-guest"})
        self.assertEqual(dependencies(jobs["product-tests"]), {"vm-guest", "compare"})
        self.assertEqual(jobs["product-tests"]["if"], "${{ !cancelled() }}")
        self.assertEqual(jobs["product-tests"]["uses"], "./.github/workflows/ci.yml")
        self.assertEqual(
            dependencies(jobs["ci"]),
            {"repository-checks", "build", "vm-guest", "compare", "product-tests"},
        )
        for event in ("push", "pull_request"):
            self.assertEqual(set(pipeline[True][event]), {"branches"})
        standalone = yaml.safe_load((workflows / "ci.yml").read_text())
        self.assertEqual(set(standalone[True]), {"workflow_call", "workflow_dispatch"})

    def test_publication_consumes_shared_verified_artifacts_after_acceptance(self):
        workflows = ROOT / ".github/workflows"
        shared = yaml.safe_load((workflows / "distribution.yml").read_text())["jobs"]
        self.assertEqual(shared["quality"]["uses"], "./.github/workflows/ci.yml")
        self.assertEqual(shared["wheels"]["uses"], "./.github/workflows/wheel.yml")
        self.assertEqual(dependencies(shared["wheels"]), set())
        self.assertEqual(dependencies(shared["acceptance"]), {"wheels"})
        self.assertEqual(dependencies(shared["prepare-native"]), {"wheels"})
        self.assertEqual(dependencies(shared["installer"]), {"prepare-native"})
        self.assertEqual(dependencies(shared["verify"]), {"quality", "acceptance", "installer"})
        self.assertEqual(shared["verify"]["name"], "Verify release artifact set")
        self.assertEqual(
            {row["platform"] for row in shared["installer"]["strategy"]["matrix"]["include"]},
            {"linux-x86_64", "macos-arm64"},
        )
        uploads = {
            step["with"]["name"]
            for step in shared["prepare-native"]["steps"]
            if step.get("uses", "").startswith("actions/upload-artifact@")
        }
        inputs = {
            step["with"]["name"]
            for step in shared["installer"]["steps"]
            if step.get("uses", "").startswith("actions/download-artifact@")
        }
        self.assertEqual(uploads, {"${{ inputs.artifact_prefix }}-native"})
        self.assertEqual(inputs, uploads)
        for channel, publisher in [("nightly", "publish"), ("release", "github-release")]:
            with self.subTest(channel=channel):
                jobs = yaml.safe_load((workflows / f"{channel}.yml").read_text())["jobs"]
                self.assertEqual(jobs["verify"]["uses"], "./.github/workflows/distribution.yml")
                self.assertIn("verify", dependencies(jobs[publisher]))
                downloads = {
                    step["with"]["name"]
                    for step in jobs[publisher]["steps"]
                    if step.get("uses", "").startswith("actions/download-artifact@")
                }
                self.assertEqual(downloads, {f"{channel}-wheels", f"{channel}-native"})
        release = yaml.safe_load((workflows / "release.yml").read_text())["jobs"]
        self.assertIn("github-release", dependencies(release["pypi-publish"]))
