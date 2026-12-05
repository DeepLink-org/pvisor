from __future__ import annotations

import ast
import json
import os
import subprocess
import sys
import unittest
import zipfile
from contextlib import ExitStack
from pathlib import Path
from unittest import mock

from tests.fixtures import ROOT, workspace
from tests.packaging_fixtures import (
    APPLICATION_BINARIES,
    _resolved_fixture,
    _write_version_tree,
    _write_wheel,
    build_backend,
    nightly_version,
    release_artifacts,
    release_version,
    wheel_stage,
    wheel_verify,
)


class ReleasePackagingTests(unittest.TestCase):
    def setUp(self):
        patcher = mock.patch.object(
            wheel_stage.firmware_build, "prepare_native_kernel", return_value=None
        )
        self.native_kernel = patcher.start()
        self.addCleanup(patcher.stop)

    def test_install_receipt_is_published_only_after_success_and_never_claims_vm(self):
        with workspace() as (root, resources):
            wheel = root / "pvisor_sandbox-1.2.3-py3-none-macosx_11_0_arm64.whl"
            wheel.write_bytes(b"installed wheel")
            resources.enter_context(mock.patch.dict(os.environ, {"GITHUB_SHA": "a" * 40}))
            report = root / "result.json"

            def create_environment(builder, environment):
                scripts = wheel_verify._installed_script_dir(environment)
                scripts.mkdir(parents=True)
                for name in wheel_verify.expected_binaries(wheel):
                    executable = scripts / name
                    executable.write_bytes(b"binary")
                    executable.chmod(0o755)

            resources.enter_context(
                mock.patch.object(wheel_verify.venv.EnvBuilder, "create", create_environment)
            )
            run = resources.enter_context(
                mock.patch.object(wheel_verify, "_run", return_value="pvisor 1.2.3")
            )
            run.side_effect = RuntimeError("installation failed")
            with self.assertRaisesRegex(RuntimeError, "installation failed"):
                wheel_verify.install_smoke(wheel, "1.2.3", install_log=report)
            self.assertFalse(report.exists())
            run.side_effect = None
            wheel_verify.install_smoke(wheel, "1.2.3", install_log=report)
            receipt = json.loads(report.read_text())
            self.assertEqual(
                receipt,
                {
                    "version": "1.2.3",
                    "source_sha": "a" * 40,
                    "wheel": wheel.name,
                    "wheel_sha256": wheel_verify.hashlib.sha256(wheel.read_bytes()).hexdigest(),
                    "status": "PASS",
                    "coverage": "install-smoke",
                },
            )

            run.side_effect = RuntimeError("retry installation failed")
            with self.assertRaisesRegex(RuntimeError, "retry installation failed"):
                wheel_verify.install_smoke(wheel, "1.2.3", install_log=report)
            self.assertFalse(report.exists())
            run.side_effect = None
            wheel_verify.install_smoke(wheel, "1.2.3", install_log=report)
            self.assertEqual(json.loads(report.read_text())["status"], "PASS")

            def mutate_wheel(*args, **kwargs):
                wheel.write_bytes(b"replaced while installing")
                return "pvisor 1.2.3"

            run.side_effect = mutate_wheel
            with self.assertRaisesRegex(RuntimeError, "wheel changed"):
                wheel_verify.install_smoke(wheel, "1.2.3", install_log=report)
            self.assertFalse(report.exists())
            run.side_effect = None

            def accept(*args):
                report.write_text(json.dumps({"steps": [{"step": "finished"}]}))

            def failed_cleanup(*args):
                accept(*args)
                raise RuntimeError("VM cleanup failed")

            with mock.patch.object(wheel_verify, "acceptance", side_effect=failed_cleanup):
                with self.assertRaisesRegex(RuntimeError, "VM cleanup failed"):
                    wheel_verify.install_smoke(wheel, "1.2.3", acceptance_log=report)
            self.assertNotIn("status", json.loads(report.read_text()))
            with mock.patch.object(wheel_verify, "acceptance", side_effect=accept):
                wheel_verify.install_smoke(wheel, "1.2.3", acceptance_log=report)
            receipt = json.loads(report.read_text())
            self.assertEqual(receipt["status"], "PASS")
            self.assertEqual(receipt["coverage"], "vm-recovery")
            self.assertEqual(receipt["steps"], [{"step": "finished"}])

            install_report = root / "install.json"
            install_report.write_text(report.read_text())
            run.side_effect = RuntimeError("retry installation failed")
            with self.assertRaisesRegex(RuntimeError, "retry installation failed"):
                wheel_verify.install_smoke(
                    wheel, "1.2.3", acceptance_log=report, install_log=install_report
                )
            self.assertFalse(report.exists())
            self.assertFalse(install_report.exists())
            run.side_effect = None
            with mock.patch.object(wheel_verify, "acceptance", side_effect=accept):
                wheel_verify.install_smoke(
                    wheel, "1.2.3", acceptance_log=report, install_log=install_report
                )
            self.assertNotIn("status", json.loads(report.read_text()))
            self.assertEqual(json.loads(install_report.read_text())["coverage"], "vm-recovery")

    def test_wheel_backend_stages_before_setuptools_and_propagates_native_failure(self):
        settings = {"cargo-profile": "dev"}
        with (
            mock.patch.dict(os.environ, {}, clear=True),
            mock.patch.object(build_backend, "stage_wheel_binaries") as stage,
            mock.patch.object(
                build_backend.setuptools_backend, "build_wheel", return_value="product.whl"
            ) as build,
        ):
            pipeline = mock.Mock()
            pipeline.attach_mock(stage, "stage")
            pipeline.attach_mock(build, "build")
            self.assertEqual(
                build_backend.build_wheel("wheels", settings, "metadata"), "product.whl"
            )
            self.assertEqual([call[0] for call in pipeline.mock_calls], ["stage", "build"])
            self.assertEqual(stage.call_args.args[0].profile, "dev")
            self.assertTrue(stage.call_args.args[0].bundle_firmware)
            build.assert_called_once_with("wheels", settings, "metadata")
            stage.side_effect = RuntimeError("native build failed")
            build.reset_mock()
            with self.assertRaisesRegex(RuntimeError, "native build failed"):
                build_backend.build_wheel("wheels", settings, "metadata")
            build.assert_not_called()

    def test_nonwheel_backend_hooks_restore_environment_without_native_builds(self):
        settings = {"cargo-profile": "dev"}
        # The shared environment guard is exercised with absent/present values
        # on both return and failure, without repeating its matrix per hook.
        for hook, delegate, args, previous, fail in [
            ("build_editable", "build_editable", ("wheels", settings, "metadata"), None, False),
            ("build_sdist", "build_sdist", ("sources", settings), "external", False),
            (
                "prepare_metadata_for_build_wheel",
                "prepare_metadata_for_build_wheel",
                ("metadata", settings),
                None,
                True,
            ),
            (
                "prepare_metadata_for_build_editable",
                "prepare_metadata_for_build_wheel",
                ("metadata", settings),
                "external",
                True,
            ),
        ]:
            with self.subTest(hook=hook):

                def package(*forwarded):
                    self.assertEqual(os.environ["PVISOR_SETUP_SKIP_NATIVE_SCRIPTS"], "1")
                    if fail:
                        raise RuntimeError("packaging failed")
                    return "artifact"

                env = {} if previous is None else {"PVISOR_SETUP_SKIP_NATIVE_SCRIPTS": previous}
                with (
                    mock.patch.dict(os.environ, env, clear=True),
                    mock.patch.object(build_backend, "stage_wheel_binaries") as stage,
                    mock.patch.object(
                        build_backend.setuptools_backend, delegate, side_effect=package
                    ) as backend,
                ):
                    if fail:
                        with self.assertRaisesRegex(RuntimeError, "packaging failed"):
                            getattr(build_backend, hook)(*args)
                    else:
                        self.assertEqual(getattr(build_backend, hook)(*args), "artifact")
                    backend.assert_called_once_with(*args)
                    stage.assert_not_called()
                    self.assertEqual(os.environ.get("PVISOR_SETUP_SKIP_NATIVE_SCRIPTS"), previous)

    def test_release_version_accepts_matching_stable_tag(self):
        with workspace() as (tmp_path, resources):
            _write_version_tree(tmp_path, pyproject="1.2.3", cargo="1.2.3", package="1.2.3")
            assert release_version.validate_versions("v1.2.3", tmp_path) == "1.2.3"

    def test_release_version_rejects_non_stable_tags(self):
        for tag in ["1.2.3", "v1.2", "v1.2.3rc1", "v01.2.3"]:
            with self.subTest(tag=tag):
                with workspace() as (tmp_path, resources):
                    _write_version_tree(tmp_path, pyproject="1.2.3", cargo="1.2.3", package="1.2.3")
                    with self.assertRaises(release_version.ReleaseValidationError):
                        release_version.validate_versions(tag, tmp_path)

    def test_release_version_rejects_mismatched_sources(self):
        with workspace() as (tmp_path, resources):
            _write_version_tree(tmp_path, pyproject="1.2.3", cargo="1.2.4", package="1.2.3")
            with self.assertRaisesRegex(release_version.ReleaseValidationError, "do not match"):
                release_version.validate_versions("v1.2.3", tmp_path)

    def test_release_version_rejects_tag_version_mismatch(self):
        with workspace() as (tmp_path, resources):
            _write_version_tree(tmp_path, pyproject="1.2.3", cargo="1.2.3", package="1.2.3")
            with self.assertRaisesRegex(release_version.ReleaseValidationError, "does not match"):
                release_version.validate_versions("v1.2.4", tmp_path)

    def test_nightly_version_updates_python_package(self):
        with workspace() as (tmp_path, resources):
            _write_version_tree(tmp_path, pyproject="1.2.3", cargo="1.2.3", package="1.2.3")
            resources.enter_context(mock.patch.object(nightly_version, "ROOT", tmp_path))
            resources.enter_context(
                mock.patch.object(sys, "argv", ["set_nightly_local_version.py", "g42.abcdef0"])
            )
            nightly_version.main()
            assert set(release_version.read_versions(tmp_path).values()) == {"1.2.3+g42.abcdef0"}

    def test_release_artifacts_reject_wrong_distribution(self):
        for name in ["pvisor", "legacy-package", "unrelated"]:
            with self.subTest(name=name):
                with workspace() as (tmp_path, resources):
                    for platform in ("manylinux_2_28_x86_64", "macosx_11_0_arm64"):
                        wheel = tmp_path / f"pvisor_sandbox-1.2.3-py3-none-{platform}.whl"
                        _write_wheel(wheel, "1.2.3", name=name)
                    with self.assertRaisesRegex(
                        release_artifacts.ArtifactValidationError, "METADATA Name"
                    ):
                        release_artifacts.validate_artifacts(tmp_path, "1.2.3")
                    with self.assertRaisesRegex(RuntimeError, "wheel Name"):
                        wheel_verify._wheel_contents(wheel)

    def test_release_artifacts_accept_supported_matrix(self):
        for version in ["1.2.3", "1.2.3+g42.abcdef0"]:
            with self.subTest(version=version):
                with workspace() as (tmp_path, resources):
                    names = [
                        f"pvisor_sandbox-{version}-py3-none-manylinux_2_28_x86_64.whl",
                        f"pvisor_sandbox-{version}-py3-none-macosx_11_0_arm64.whl",
                    ]
                    for name in names:
                        _write_wheel(tmp_path / name, version)

                    found = release_artifacts.validate_artifacts(tmp_path, version)
                    assert set(found) == {"linux-x86_64", "macos-arm64"}

    def test_release_artifacts_reject_missing_platform(self):
        with workspace() as (tmp_path, resources):
            version = "1.2.3"
            _write_wheel(
                tmp_path / f"pvisor_sandbox-{version}-py3-none-macosx_11_0_arm64.whl",
                version,
            )
            with self.assertRaisesRegex(
                release_artifacts.ArtifactValidationError, "expected 2 wheels"
            ):
                release_artifacts.validate_artifacts(tmp_path, version)

    def test_release_artifacts_reject_metadata_version_mismatch(self):
        with workspace() as (tmp_path, resources):
            filename_version = "1.2.3"
            names = [
                f"pvisor_sandbox-{filename_version}-py3-none-manylinux_2_28_x86_64.whl",
                f"pvisor_sandbox-{filename_version}-py3-none-macosx_11_0_arm64.whl",
            ]
            for name in names:
                _write_wheel(tmp_path / name, "1.2.4")

            with self.assertRaisesRegex(
                release_artifacts.ArtifactValidationError, "METADATA version"
            ):
                release_artifacts.validate_artifacts(tmp_path, filename_version)

    def test_release_artifacts_reject_oversized_wheel(self):
        with workspace() as (tmp_path, resources):
            version = "1.2.3"
            names = [
                f"pvisor_sandbox-{version}-py3-none-manylinux_2_28_x86_64.whl",
                f"pvisor_sandbox-{version}-py3-none-macosx_11_0_arm64.whl",
            ]
            for name in names:
                _write_wheel(tmp_path / name, version)

            with self.assertRaisesRegex(release_artifacts.ArtifactValidationError, "exceeds"):
                release_artifacts.validate_artifacts(tmp_path, version, max_bytes=1)

    def test_build_backend_options_only_skip_firmware_for_editable_builds(self):
        for editable, bundle_firmware in [(True, False), (False, True)]:
            with self.subTest(editable=editable, bundle_firmware=bundle_firmware):
                options = wheel_stage.options_from_build_backend(None, editable=editable)

                assert options.bundle_firmware is bundle_firmware

    def test_staging_resolves_once_for_components_and_receipt(self):
        for macos in [False, True]:
            for selector in [
                None,
                "PVISOR_LIBKRUNFW_PATH",
                "PVISOR_KRUNFW_PATH",
                "PVISOR_KRUNFW_KERNEL_BUNDLE",
            ]:
                with self.subTest(macos=macos, selector=selector):
                    with workspace() as (tmp_path, resources):
                        import json
                        from types import SimpleNamespace
                        from unittest.mock import Mock

                        for variable in (
                            "PVISOR_LIBKRUNFW_PATH",
                            "PVISOR_KRUNFW_PATH",
                            "PVISOR_KRUNFW_KERNEL_BUNDLE",
                        ):
                            resources.enter_context(mock.patch.dict(os.environ))
                            os.environ.pop(variable, None)
                        source = tmp_path / ("libkrunfw.5.dylib" if macos else "libkrunfw.so.5.0.0")
                        source.write_bytes(b"selected firmware")
                        bundle = tmp_path / "bundle"
                        bundle.mkdir()
                        (bundle / "kernel.bin").write_bytes(b"selected kernel")
                        (bundle / "kernel.json").write_text("{}")
                        native = tmp_path / "native"
                        native.mkdir()
                        (native / "kernel.bin").write_bytes(b"native kernel input")
                        (native / "kernel.json").write_text('{"kernel":"rust-native"}')
                        (native / "pvisor-kernel.SOURCE").write_text(
                            json.dumps(
                                {
                                    "origin": "local-native-build",
                                    "artifacts": {
                                        name: wheel_stage.firmware_build.sha256(native / name)
                                        for name in ("kernel.bin", "kernel.json")
                                    },
                                }
                            )
                        )
                        self.native_kernel.reset_mock()
                        self.native_kernel.return_value = native
                        if selector:
                            resources.enter_context(
                                mock.patch.dict(
                                    os.environ,
                                    {
                                        selector: str(
                                            str(bundle if selector.endswith("BUNDLE") else source)
                                        )
                                    },
                                )
                            )
                        build_firmware = Mock(return_value=source)
                        resources.enter_context(
                            mock.patch.object(
                                wheel_stage.firmware_build, "build_firmware", build_firmware
                            )
                        )
                        resolver = Mock(wraps=wheel_stage.firmware_build.resolve_firmware)
                        resources.enter_context(
                            mock.patch.object(
                                wheel_stage.firmware_build, "resolve_firmware", resolver
                            )
                        )
                        resources.enter_context(
                            mock.patch.object(wheel_stage, "WHEEL_DATA", tmp_path / "wheel-data")
                        )
                        resources.enter_context(
                            mock.patch.object(wheel_stage, "_prepare_zig_file_limit", lambda: None)
                        )
                        resources.enter_context(
                            mock.patch.object(wheel_stage, "_sign_macos_pvisor", lambda path: None)
                        )
                        binaries = tmp_path / "binaries"
                        binaries.mkdir()
                        environments = []

                        def popen(command, **kwargs):
                            environments.append(kwargs["env"])
                            names = (
                                ("pvisor-daemon",)
                                if "pvisor-daemon" in command
                                else wheel_stage.CLI_BINARIES
                            )
                            messages = []
                            for name in names:
                                executable = binaries / name
                                executable.write_bytes(b"binary")
                                messages.append(
                                    json.dumps(
                                        {
                                            "reason": "compiler-artifact",
                                            "executable": str(executable),
                                            "target": {"name": name, "kind": ["bin"]},
                                        }
                                    )
                                )
                            # Later components and staging must not re-read a changed selector.
                            resources.enter_context(
                                mock.patch.dict(
                                    os.environ,
                                    {
                                        "PVISOR_LIBKRUNFW_PATH": str(tmp_path / "wrong-input"),
                                        "PVISOR_BUILD_NATIVE_KERNEL_BUNDLE": str(
                                            tmp_path / "wrong-native"
                                        ),
                                    },
                                )
                            )
                            return SimpleNamespace(stdout=messages, wait=lambda: 0)

                        resources.enter_context(
                            mock.patch.object(wheel_stage.subprocess, "Popen", popen)
                        )
                        options = wheel_stage.BuildOptions(
                            target="aarch64-apple-darwin" if macos else "x86_64-unknown-linux-musl"
                        )
                        staged = wheel_stage.stage_wheel_binaries(options)
                        resolver.assert_called_once()
                        self.native_kernel.assert_called_once_with(
                            options.target,
                            target_dir=options.target_dir,
                            jobs=options.jobs,
                            offline=options.offline or options.frozen,
                        )
                        assert build_firmware.call_count == (0 if selector else 1)
                        assert len(environments) == 2
                        cargo_variable = (
                            "PVISOR_KRUNFW_KERNEL_BUNDLE"
                            if selector == "PVISOR_KRUNFW_KERNEL_BUNDLE"
                            else "PVISOR_KRUNFW_PATH"
                        )
                        selected = bundle if cargo_variable.endswith("BUNDLE") else source
                        for env in environments:
                            assert env[cargo_variable] == str(selected)
                            assert env["PVISOR_BUILD_NATIVE_KERNEL_BUNDLE"] == str(native)
                            assert "PVISOR_LIBKRUNFW_PATH" not in env
                            assert ("PVISOR_KRUNFW_PATH" in env) != (
                                "PVISOR_KRUNFW_KERNEL_BUNDLE" in env
                            )
                        record = json.loads((staged / "libkrunfw.SOURCE").read_text())
                        assert record["rust_native_kernel"]["artifacts"]["kernel.bin"] == (
                            wheel_stage.firmware_build.sha256(native / "kernel.bin")
                        )
                        assert record["path"] == str(selected)
                        if cargo_variable.endswith("BUNDLE"):
                            assert record["files"][
                                "kernel.bin"
                            ] == wheel_stage.firmware_build.sha256(bundle / "kernel.bin")
                        else:
                            assert record["firmware_sha256"] == wheel_stage.firmware_build.sha256(
                                source
                            )
                        assert not (staged / source.name).exists()
                        assert not (binaries / source.name).exists()
                        assert not (staged / "kernel.bin").exists()
                        assert not (staged / "kernel.json").exists()
                        assert (binaries / "libkrunfw.SOURCE").read_bytes() == (
                            staged / "libkrunfw.SOURCE"
                        ).read_bytes()

    def test_native_build_failure_prevents_product_compilation_and_staging(self):
        with workspace() as (tmp_path, resources):
            resources.enter_context(
                mock.patch.object(
                    wheel_stage.firmware_build,
                    "resolve_firmware",
                    return_value=_resolved_fixture(tmp_path),
                )
            )
            self.native_kernel.side_effect = RuntimeError("native kernel build failed")
            cargo = resources.enter_context(mock.patch.object(wheel_stage.subprocess, "Popen"))
            with self.assertRaisesRegex(RuntimeError, "native kernel build failed"):
                wheel_stage.stage_wheel_binaries(
                    wheel_stage.BuildOptions(
                        target="x86_64-unknown-linux-musl",
                    )
                )
            cargo.assert_not_called()

    def test_runtime_kernel_selection_never_changes_the_two_build_payloads(self):
        with workspace() as (tmp_path, resources):
            linux = _resolved_fixture(tmp_path)
            resources.enter_context(
                mock.patch.object(
                    wheel_stage.firmware_build,
                    "resolve_firmware",
                    return_value=linux,
                )
            )
            native = tmp_path / "native"
            native.mkdir()
            for name in ("kernel.bin", "kernel.json"):
                (native / name).write_bytes(b"fixed native build input")
            (native / "pvisor-kernel.SOURCE").write_text(
                json.dumps(
                    {
                        "artifacts": {
                            name: wheel_stage.firmware_build.sha256(native / name)
                            for name in ("kernel.bin", "kernel.json")
                        },
                    }
                )
            )
            self.native_kernel.return_value = native
            options = wheel_stage.BuildOptions(target="x86_64-unknown-linux-musl")
            for selector in (None, "linux", "rust-native", "invalid"):
                with self.subTest(selector=selector), mock.patch.dict(os.environ):
                    os.environ.pop("PVISOR_GUEST_KERNEL", None)
                    if selector is not None:
                        os.environ["PVISOR_GUEST_KERNEL"] = selector
                    resolved = wheel_stage._resolve_firmware(options)
                    self.assertEqual(resolved.path, linux.path)
                    self.assertEqual(resolved.native_bundle, native)
                    self.assertEqual(
                        resolved.cargo_env,
                        {
                            "PVISOR_KRUNFW_PATH": str(linux.path),
                            "PVISOR_BUILD_NATIVE_KERNEL_BUNDLE": str(native),
                        },
                    )
            self.assertEqual(self.native_kernel.call_count, 4)

    def test_build_backend_options_accept_explicit_cargo_settings(self):
        options = wheel_stage.options_from_build_backend(
            {
                "cargo-profile": "dev",
                "cargo-locked": "false",
                "cargo-jobs": "3",
                "bundle-firmware": "false",
            },
            editable=False,
        )

        assert options.profile == "dev"
        assert options.locked is False
        assert options.jobs == "3"
        assert options.bundle_firmware is False

    def test_editable_staging_does_not_bundle_firmware(self):
        with workspace() as (tmp_path, resources):
            artifacts = {}
            for name in (*wheel_stage.EXPECTED_BINARIES, "pvisor-memory-pool"):
                artifact = tmp_path / "artifacts" / name
                artifact.parent.mkdir(exist_ok=True)
                artifact.write_text(name, encoding="utf-8")
                artifacts[name] = artifact

            wheel_data = tmp_path / "wheel-data"
            stale_scripts = wheel_data / "scripts"
            stale_scripts.mkdir(parents=True)
            (stale_scripts / "pvisor-memory-pool").write_bytes(b"stale binary")
            resources.enter_context(mock.patch.object(wheel_stage, "WHEEL_DATA", wheel_data))
            resources.enter_context(
                mock.patch.object(wheel_stage, "_build", lambda _options, **kwargs: artifacts)
            )
            resources.enter_context(
                mock.patch.object(wheel_stage, "_is_macos", lambda _options: False)
            )

            resources.enter_context(
                mock.patch.object(
                    wheel_stage, "_resolve_firmware", lambda options: _resolved_fixture(tmp_path)
                )
            )

            scripts = wheel_stage.stage_wheel_binaries(
                wheel_stage.BuildOptions(bundle_firmware=False)
            )

            assert {path.name for path in scripts.iterdir()} == set(wheel_stage.EXPECTED_BINARIES)

    def test_release_staging_resolves_firmware_before_build(self):
        with ExitStack() as resources:
            events: list[str] = []

            def missing_firmware(_options):
                events.append("firmware")
                raise RuntimeError("missing firmware")

            def unexpected_build(_options):
                events.append("build")
                raise AssertionError("Cargo must not run before firmware is ready")

            resources.enter_context(
                mock.patch.object(wheel_stage, "_is_macos", lambda _options: True)
            )
            resources.enter_context(
                mock.patch.object(wheel_stage, "_resolve_firmware", missing_firmware)
            )
            resources.enter_context(mock.patch.object(wheel_stage, "_build", unexpected_build))

            with self.assertRaisesRegex(RuntimeError, "missing firmware"):
                wheel_stage.stage_wheel_binaries(wheel_stage.BuildOptions())

            assert events == ["firmware"]

    def test_firmware_source_prefers_explicit_path(self):
        with workspace() as (tmp_path, resources):
            firmware = tmp_path / "libkrunfw.5.dylib"
            firmware.write_bytes(b"firmware")
            resources.enter_context(
                mock.patch.dict(os.environ, {"PVISOR_LIBKRUNFW_PATH": str(str(tmp_path))})
            )

            resolved = wheel_stage._resolve_firmware(
                wheel_stage.BuildOptions(target="aarch64-apple-darwin")
            )

            assert resolved.path == firmware.resolve()
            assert resolved.library_name == firmware.name

    def test_firmware_source_builds_in_tree_when_path_is_not_configured(self):
        with workspace() as (tmp_path, resources):
            firmware = tmp_path / "libkrunfw.5.dylib"
            firmware.write_bytes(b"firmware")
            resources.enter_context(mock.patch.dict(os.environ))
            os.environ.pop("PVISOR_LIBKRUNFW_PATH", None)
            resources.enter_context(
                mock.patch.object(
                    wheel_stage.firmware_build, "build_firmware", lambda *args, **kwargs: firmware
                )
            )

            resolved = wheel_stage._resolve_firmware(
                wheel_stage.BuildOptions(target="aarch64-apple-darwin")
            )

            assert resolved.path == firmware
            assert resolved.library_name == firmware.name

    def test_daemon_cargo_command_selects_native_static_package(self):
        with ExitStack() as resources:
            resources.enter_context(mock.patch.object(wheel_stage.sys, "platform", "linux"))
            resources.enter_context(
                mock.patch.object(wheel_stage.platform, "machine", lambda: "x86_64")
            )
            command = wheel_stage._cargo_command(wheel_stage.BuildOptions(), component="daemon")
            assert command[command.index("-p") + 1] == "pvisor-daemon"
            assert command[command.index("--bin") + 1] == "pvisor-daemon"
            assert command.count("-p") == 1
            assert "--features" not in command
            assert "--bins" not in command
            assert "pvisor" not in command
            assert "nativepvisor" not in command
            assert command[:2] == ["cargo", "zigbuild"]
            assert command[command.index("--target") + 1] == "x86_64-unknown-linux-musl"

    def test_daemon_builds_natively_on_macos(self):
        command = wheel_stage._cargo_command(
            wheel_stage.BuildOptions(target="aarch64-apple-darwin"), component="daemon"
        )
        assert command[:2] == ["cargo", "build"]
        assert command[command.index("--bin") + 1] == "pvisor-daemon"
        assert command[command.index("--target") + 1] == "aarch64-apple-darwin"

    def test_wheel_build_separates_daemon_from_native_components(self):
        with workspace() as (tmp_path, resources):
            resources.enter_context(
                mock.patch.object(wheel_stage, "_is_macos", lambda options: False)
            )
            calls = []
            resources.enter_context(
                mock.patch.object(
                    wheel_stage, "_resolve_firmware", lambda options: _resolved_fixture(tmp_path)
                )
            )

            def build_component(options, *, component="cli", firmware=None):
                calls.append(component)
                names = ("pvisor-daemon",) if component == "daemon" else wheel_stage.CLI_BINARIES
                return {name: tmp_path / name for name in names}

            resources.enter_context(
                mock.patch.object(wheel_stage, "_build_component", build_component)
            )
            artifacts = wheel_stage._build(wheel_stage.BuildOptions())
            assert calls == ["cli", "daemon"]
            assert set(artifacts) == set(wheel_stage.EXPECTED_BINARIES)
            assert wheel_stage.EXPECTED_BINARIES == wheel_verify.EXPECTED_BINARIES
            assert "pvisor-daemon" not in wheel_verify.COMPANION_BINARIES
            assert "pvisor-cluster" not in artifacts
            assert "pvisor-worker" not in artifacts

    def test_macos_wheel_signs_native_components_and_includes_daemon(self):
        with workspace() as (tmp_path, resources):
            artifacts = {}
            for name in wheel_stage.EXPECTED_BINARIES:
                artifact = tmp_path / name
                artifact.write_bytes(b"binary")
                artifacts[name] = artifact
            signed = []
            resources.enter_context(
                mock.patch.object(wheel_stage, "WHEEL_DATA", tmp_path / "wheel-data")
            )
            resources.enter_context(
                mock.patch.object(wheel_stage, "_build", lambda options, **kwargs: artifacts)
            )
            resources.enter_context(
                mock.patch.object(
                    wheel_stage, "_resolve_firmware", lambda options: _resolved_fixture(tmp_path)
                )
            )
            resources.enter_context(
                mock.patch.object(wheel_stage, "_is_macos", lambda options: True)
            )
            resources.enter_context(
                mock.patch.object(
                    wheel_stage, "_sign_macos_pvisor", lambda path: signed.append(path.name)
                )
            )
            scripts = wheel_stage.stage_wheel_binaries(
                wheel_stage.BuildOptions(bundle_firmware=False)
            )
            assert signed == list(wheel_stage.EXPECTED_BINARIES)
            assert "pvisor-daemon" in signed
            assert {path.name for path in scripts.iterdir()} == set(wheel_stage.EXPECTED_BINARIES)

    def test_cargo_command_selects_static_musl_on_linux(self):
        with ExitStack() as resources:
            resources.enter_context(mock.patch.object(wheel_stage.sys, "platform", "linux"))
            resources.enter_context(
                mock.patch.object(wheel_stage.platform, "machine", lambda: "x86_64")
            )
            command = wheel_stage._cargo_command(wheel_stage.BuildOptions())
            assert [command[index + 1] for index, arg in enumerate(command) if arg == "-p"] == [
                "pvisor-cli"
            ]
            assert [
                command[index + 1] for index, arg in enumerate(command) if arg == "--bin"
            ] == list(wheel_stage.CLI_BINARIES)
            assert "pvisor-cli/gateway" in command
            assert "pvisor/gateway" not in command
            assert "--bins" not in command
            assert "pvisor-memory-pool" not in command
            assert "pvisor-cluster" not in command
            assert "pvisor-worker" not in command
            assert "pvisor-daemon" not in command
            assert command[:2] == ["cargo", "zigbuild"]
            assert command[command.index("--target") + 1] == "x86_64-unknown-linux-musl"
            with self.assertRaisesRegex(RuntimeError, "unsupported wheel target"):
                wheel_stage._normalize_target("x86_64-unknown-linux-gnu")

    def test_static_linux_rejects_dynamic_dependencies(self):
        for headers, dynamic in [("INTERP", ""), ("LOAD", "(NEEDED) Shared library: [libc.so.6]")]:
            with self.subTest(headers=headers, dynamic=dynamic):
                with ExitStack() as resources:
                    resources.enter_context(
                        mock.patch.object(
                            wheel_verify,
                            "_run",
                            lambda command: headers if "-l" in command else dynamic,
                        )
                    )
                    with self.assertRaisesRegex(RuntimeError, "fully static"):
                        wheel_verify._assert_static_linux("pvisor", Path("pvisor"))

    def test_static_linux_accepts_static_pie(self):
        with ExitStack() as resources:
            resources.enter_context(
                mock.patch.object(
                    wheel_verify,
                    "_run",
                    lambda command: "LOAD DYNAMIC" if "-l" in command else "(RELACOUNT)",
                )
            )
            wheel_verify._assert_static_linux("pvisor", Path("pvisor"))

    def test_linux_wheel_embeds_firmware(self):
        with workspace() as (tmp_path, resources):
            resources.enter_context(
                mock.patch.object(
                    wheel_stage, "_resolve_firmware", lambda options: _resolved_fixture(tmp_path)
                )
            )
            artifact = tmp_path / "pvisor"
            artifact.write_bytes(b"static pvisor with embedded kernel")
            resources.enter_context(
                mock.patch.object(wheel_stage, "WHEEL_DATA", tmp_path / "wheel-data")
            )
            resources.enter_context(
                mock.patch.object(
                    wheel_stage,
                    "_build",
                    lambda options, **kwargs: dict.fromkeys(
                        wheel_stage.EXPECTED_BINARIES, artifact
                    ),
                )
            )
            scripts = wheel_stage.stage_wheel_binaries(
                wheel_stage.BuildOptions(target="x86_64-unknown-linux-musl")
            )
            assert {p.name for p in scripts.iterdir()} == set(wheel_stage.EXPECTED_BINARIES) | {
                "libkrunfw.SOURCE"
            }

    def test_shim_vm_build_uses_static_musl(self):
        command = wheel_stage._cargo_command(
            wheel_stage.BuildOptions(target="x86_64-unknown-linux-musl"), component="shim-vm"
        )
        assert command[:2] == ["cargo", "zigbuild"]
        assert command[command.index("-p") + 1] == "pvisor-shim"
        assert command[command.index("--features") + 1] == "vm"

    def test_all_build_selects_platform_binaries_and_reuses_firmware(self):
        for target, components in (
            ("x86_64-unknown-linux-musl", ["cli", "daemon", "shim-vm", "guest"]),
            ("aarch64-unknown-linux-musl", ["cli", "daemon", "guest"]),
            ("aarch64-apple-darwin", ["cli", "daemon"]),
        ):
            with self.subTest(target=target), workspace() as (root, resources):
                firmware = _resolved_fixture(root)
                resolve = resources.enter_context(
                    mock.patch.object(wheel_stage, "_resolve_firmware", return_value=firmware)
                )
                calls = []

                def build_component(options, *, component="cli", firmware=None):
                    calls.append((component, firmware))
                    names = {
                        "cli": APPLICATION_BINARIES,
                        "daemon": ("pvisor-daemon",),
                        "shim-vm": ("containerd-shim-pvisor-v2",),
                        "guest": ("pvisor-guest",),
                    }[component]
                    return {name: root / name for name in names}

                resources.enter_context(
                    mock.patch.object(wheel_stage, "_build_component", build_component)
                )
                options = wheel_stage.BuildOptions(target=target)
                artifacts = wheel_stage._build_all(options)
                expected = set(wheel_stage.EXPECTED_BINARIES)
                if "shim-vm" in components:
                    expected.update(("pvisor-daemon", "containerd-shim-pvisor-v2", "pvisor-guest"))
                elif "guest" in components:
                    expected.add("pvisor-guest")
                assert set(artifacts) == expected
                resolve.assert_called_once_with(options)
                assert [component for component, _ in calls] == components
                for component, resolved in calls:
                    assert resolved is (None if component == "guest" else firmware)

    def test_guest_build_selects_only_the_standalone_guest(self):
        command = wheel_stage._cargo_command(
            wheel_stage.BuildOptions(target="x86_64-unknown-linux-musl"), component="guest"
        )
        assert command[command.index("-p") + 1] == "pvisor-guest"
        assert command[command.index("--bin") + 1] == "pvisor-guest"
        assert "--features" not in command

    def test_host_shim_build_skips_firmware_and_requires_reported_binary(self):
        import json
        from types import SimpleNamespace

        with workspace() as (root, resources):
            firmware = resources.enter_context(mock.patch.object(wheel_stage, "_resolve_firmware"))
            resources.enter_context(mock.patch.object(wheel_stage, "_prepare_zig_file_limit"))
            binary = root / "containerd-shim-pvisor-v2"
            options = wheel_stage.BuildOptions(target="x86_64-unknown-linux-musl")
            for outcome in ("success", "missing", "failed"):
                with self.subTest(outcome=outcome):
                    process = SimpleNamespace(
                        stdout=[
                            json.dumps(
                                {
                                    "reason": "compiler-artifact",
                                    "executable": str(binary),
                                    "target": {"name": binary.name, "kind": ["bin"]},
                                }
                            )
                        ]
                        if outcome != "missing"
                        else [],
                        wait=lambda: 1 if outcome == "failed" else 0,
                    )
                    with mock.patch.object(
                        wheel_stage.subprocess, "Popen", return_value=process
                    ) as popen:
                        if outcome == "success":
                            assert wheel_stage._build_component(options, component="shim") == {
                                binary.name: binary
                            }
                        else:
                            with self.assertRaises(
                                subprocess.CalledProcessError
                                if outcome == "failed"
                                else RuntimeError
                            ):
                                wheel_stage._build_component(options, component="shim")
                        command = popen.call_args.args[0]
                        assert command[:2] == ["cargo", "zigbuild"]
                        assert command[command.index("-p") + 1] == "pvisor-shim"
                        assert "--no-default-features" in command
                        assert "--features" not in command
            firmware.assert_not_called()

    def test_linux_wheel_requires_no_firmware_shared_library(self):
        with workspace() as (tmp_path, resources):
            wheel = tmp_path / "pvisor_sandbox-1.2.3-py3-none-manylinux_2_28_x86_64.whl"
            _write_wheel(wheel, "1.2.3")
            with zipfile.ZipFile(wheel, "a") as archive:
                for name in wheel_stage.EXPECTED_BINARIES:
                    binary = zipfile.ZipInfo(f"pvisor_sandbox-1.2.3.data/scripts/{name}")
                    binary.external_attr = 0o100755 << 16
                    archive.writestr(binary, b"static ELF")
            version, scripts, firmware = wheel_verify._wheel_contents(wheel)
            assert (
                version == "1.2.3"
                and set(scripts) == set(wheel_stage.EXPECTED_BINARIES)
                and firmware is None
            )
            with zipfile.ZipFile(wheel, "a") as archive:
                archive.writestr(
                    "pvisor_sandbox-1.2.3.data/scripts/libkrunfw.so.5", b"shared library"
                )
            with self.assertRaisesRegex(RuntimeError, "expected 0 libkrunfw"):
                wheel_verify._wheel_contents(wheel)

    def test_native_macos_build_keeps_host_target(self):
        with ExitStack() as resources:
            resources.enter_context(mock.patch.object(wheel_stage.sys, "platform", "darwin"))
            resources.enter_context(
                mock.patch.object(wheel_stage.platform, "machine", lambda: "x86_64")
            )
            command = wheel_stage._cargo_command(wheel_stage.BuildOptions())
            assert command[:2] == ["cargo", "build"] and "--target" not in command

    def test_native_macos_explicit_firmware_does_not_require_supported_builder_host(self):
        with workspace() as (tmp_path, resources):
            resources.enter_context(mock.patch.object(wheel_stage.sys, "platform", "darwin"))
            resources.enter_context(
                mock.patch.object(wheel_stage.platform, "machine", lambda: "x86_64")
            )
            for selector in (
                "PVISOR_LIBKRUNFW_PATH",
                "PVISOR_KRUNFW_PATH",
                "PVISOR_KRUNFW_KERNEL_BUNDLE",
            ):
                resources.enter_context(mock.patch.dict(os.environ))
                os.environ.pop(selector, None)
            source = tmp_path / "libkrunfw.5.dylib"
            source.write_bytes(b"external firmware")
            resources.enter_context(
                mock.patch.dict(os.environ, {"PVISOR_KRUNFW_PATH": str(str(source))})
            )
            resolved = wheel_stage._resolve_firmware(wheel_stage.BuildOptions())
            assert resolved.path == source
            assert resolved.library_name == source.name

    def test_macos_build_invokes_daemon_pipeline(self):
        with workspace() as (tmp_path, resources):
            calls = []
            resources.enter_context(
                mock.patch.object(
                    wheel_stage, "_resolve_firmware", lambda options: _resolved_fixture(tmp_path)
                )
            )
            resources.enter_context(
                mock.patch.object(wheel_stage, "_is_macos", lambda options: True)
            )

            def build_component(options, *, component="cli", firmware=None):
                calls.append(component)
                names = ("pvisor-daemon",) if component == "daemon" else wheel_stage.CLI_BINARIES
                return {name: tmp_path / name for name in names}

            resources.enter_context(
                mock.patch.object(wheel_stage, "_build_component", build_component)
            )
            artifacts = wheel_stage._build(wheel_stage.BuildOptions())
            assert calls == ["cli", "daemon"]
            assert set(artifacts) == set(wheel_stage.EXPECTED_BINARIES)

    def test_all_native_builds_prepare_firmware_before_cargo(self):
        for component in ["daemon", "native", "shim"]:
            for configured in [None, "PVISOR_KRUNFW_PATH", "PVISOR_KRUNFW_KERNEL_BUNDLE"]:
                with self.subTest(component=component, configured=configured):
                    with workspace() as (tmp_path, resources):
                        import json
                        from types import SimpleNamespace

                        for variable in (
                            "PVISOR_LIBKRUNFW_PATH",
                            "PVISOR_KRUNFW_PATH",
                            "PVISOR_KRUNFW_KERNEL_BUNDLE",
                        ):
                            resources.enter_context(mock.patch.dict(os.environ))
                            os.environ.pop(variable, None)
                        source = tmp_path / "libkrunfw.so.5"
                        source.write_bytes(b"firmware")
                        bundle = tmp_path / "bundle"
                        bundle.mkdir()
                        (bundle / "kernel.bin").write_bytes(b"kernel")
                        (bundle / "kernel.json").write_text("{}")
                        if configured:
                            resources.enter_context(
                                mock.patch.dict(
                                    os.environ,
                                    {
                                        configured: str(
                                            str(bundle if configured.endswith("BUNDLE") else source)
                                        )
                                    },
                                )
                            )
                        names = (
                            ("pvisor-daemon",)
                            if component == "daemon"
                            else ("containerd-shim-pvisor-v2",)
                            if component == "shim"
                            else wheel_stage.CLI_BINARIES
                        )
                        events = []
                        resources.enter_context(
                            mock.patch.object(
                                wheel_stage,
                                "_prepare_zig_file_limit",
                                lambda: events.append("limit"),
                            )
                        )

                        real_resolve = wheel_stage._resolve_firmware

                        def firmware(options):
                            events.append("firmware")
                            return real_resolve(options)

                        resources.enter_context(
                            mock.patch.object(
                                wheel_stage.firmware_build,
                                "build_firmware",
                                lambda *args, **kwargs: source,
                            )
                        )

                        def popen(command, **kwargs):
                            events.append("cargo")
                            assert command[:2] == ["cargo", "zigbuild"]
                            env = kwargs["env"]
                            if configured:
                                assert env[configured] == str(
                                    bundle if configured.endswith("BUNDLE") else source
                                )
                            else:
                                assert env["PVISOR_KRUNFW_PATH"] == str(tmp_path / "libkrunfw.so.5")
                            return SimpleNamespace(
                                stdout=[
                                    json.dumps(
                                        {
                                            "reason": "compiler-artifact",
                                            "executable": str(tmp_path / name),
                                            "target": {"name": name, "kind": ["bin"]},
                                        }
                                    )
                                    for name in names
                                ],
                                wait=lambda: 0,
                            )

                        resources.enter_context(
                            mock.patch.object(wheel_stage, "_resolve_firmware", firmware)
                        )
                        resources.enter_context(
                            mock.patch.object(wheel_stage.subprocess, "Popen", popen)
                        )
                        artifacts = wheel_stage._build_component(
                            wheel_stage.BuildOptions(target="x86_64-unknown-linux-musl"),
                            component={"daemon": "daemon", "shim": "shim-vm", "native": "cli"}[
                                component
                            ],
                        )
                        assert set(artifacts) == set(names)
                        assert events == ["firmware", "limit", "cargo"]

    def test_macos_build_embeds_selected_firmware_without_copying_library(self):
        with workspace() as (tmp_path, resources):
            import json
            from types import SimpleNamespace

            source = tmp_path / "firmware" / "libkrunfw.5.dylib"
            source.parent.mkdir()
            source.write_bytes(b"custom firmware")
            binaries = tmp_path / "binaries"
            binaries.mkdir()
            events = []

            def firmware(options):
                events.append("firmware")
                return wheel_stage.firmware_build.ResolvedFirmware(
                    source,
                    source.name,
                    "PVISOR_KRUNFW_PATH",
                    wheel_stage.firmware_build.source_record(source),
                )

            def popen(command, **kwargs):
                events.append("cargo")
                assert command[:2] == ["cargo", "build"]
                return SimpleNamespace(
                    stdout=[
                        json.dumps(
                            {
                                "reason": "compiler-artifact",
                                "executable": str(binaries / name),
                                "target": {"name": name, "kind": ["bin"]},
                            }
                        )
                        for name in wheel_stage.CLI_BINARIES
                    ],
                    wait=lambda: 0,
                )

            resources.enter_context(mock.patch.object(wheel_stage, "_resolve_firmware", firmware))
            resources.enter_context(mock.patch.object(wheel_stage.subprocess, "Popen", popen))
            wheel_stage._build_component(wheel_stage.BuildOptions(target="aarch64-apple-darwin"))
            assert events == ["firmware", "cargo"]
            assert not (binaries / source.name).exists()
            record = json.loads((binaries / "libkrunfw.SOURCE").read_text())
            assert record["origin"] == "explicit-firmware-input"
            assert record["firmware_sha256"] == wheel_stage.firmware_build.sha256(source)

    def test_daemon_firmware_failure_prevents_cargo(self):
        with ExitStack() as resources:
            resources.enter_context(mock.patch.dict(os.environ))
            os.environ.pop("PVISOR_KRUNFW_PATH", None)
            resources.enter_context(mock.patch.dict(os.environ))
            os.environ.pop("PVISOR_KRUNFW_KERNEL_BUNDLE", None)
            resources.enter_context(
                mock.patch.object(wheel_stage, "_prepare_zig_file_limit", lambda: None)
            )

            def missing_firmware(options):
                raise RuntimeError("missing firmware")

            def unexpected_cargo(*args, **kwargs):
                raise AssertionError("Cargo must not run without prepared firmware")

            resources.enter_context(
                mock.patch.object(wheel_stage, "_resolve_firmware", missing_firmware)
            )
            resources.enter_context(
                mock.patch.object(wheel_stage.subprocess, "Popen", unexpected_cargo)
            )
            with self.assertRaisesRegex(RuntimeError, "missing firmware"):
                wheel_stage._build_component(
                    wheel_stage.BuildOptions(target="x86_64-unknown-linux-musl"),
                    component="daemon",
                )

    def test_macos_wheel_includes_daemon_and_rejects_retired_cache(self):
        with workspace() as (tmp_path, resources):
            wheel = tmp_path / "pvisor_sandbox-1.2.3-py3-none-macosx_11_0_arm64.whl"
            _write_wheel(wheel, "1.2.3")
            with zipfile.ZipFile(wheel, "a") as archive:
                for name in wheel_stage.EXPECTED_BINARIES:
                    binary = zipfile.ZipInfo(f"pvisor_sandbox-1.2.3.data/scripts/{name}")
                    binary.external_attr = 0o100755 << 16
                    archive.writestr(binary, b"Mach-O")
            _, scripts, firmware = wheel_verify._wheel_contents(wheel)
            assert set(scripts) == set(wheel_stage.EXPECTED_BINARIES)
            assert firmware is None
            with zipfile.ZipFile(wheel, "a") as archive:
                archive.writestr("pvisor_sandbox-1.2.3.data/scripts/pvisor-cache", b"unsupported")
            with self.assertRaisesRegex(RuntimeError, "retired executable pvisor-cache"):
                wheel_verify._wheel_contents(wheel)

    def test_macos_wheel_rejects_external_firmware_dependency(self):
        with workspace() as (root, _):
            wheel = root / "pvisor_sandbox-1.2.3-py3-none-macosx_11_0_arm64.whl"
            _write_wheel(wheel, "1.2.3")
            with zipfile.ZipFile(wheel, "a") as archive:
                for name in wheel_stage.EXPECTED_BINARIES:
                    binary = zipfile.ZipInfo(f"pvisor_sandbox-1.2.3.data/scripts/{name}")
                    binary.external_attr = 0o100755 << 16
                    archive.writestr(binary, b"Mach-O")
                archive.writestr("pvisor_sandbox-1.2.3.data/scripts/libkrunfw.5.dylib", b"firmware")
            with self.assertRaisesRegex(RuntimeError, "expected 0 libkrunfw"):
                wheel_verify._wheel_contents(wheel)

    def test_wheel_verifier_rejects_unsupported_platforms(self):
        for platform in ["manylinux_2_28_aarch64", "win_amd64", "macosx_11_0_x86_64"]:
            with self.subTest(platform=platform):
                with self.assertRaisesRegex(RuntimeError, "unsupported wheel platform"):
                    wheel_verify.expected_binaries(
                        Path(f"pvisor_sandbox-1.2.3-py3-none-{platform}.whl")
                    )

    def test_native_binary_contract_excludes_retired_pool(self):
        for platform, target, expected in [
            (
                "manylinux_2_28_x86_64",
                "x86_64-unknown-linux-musl",
                (*APPLICATION_BINARIES, "pvisor-daemon"),
            ),
            ("macosx_11_0_arm64", "aarch64-apple-darwin", (*APPLICATION_BINARIES, "pvisor-daemon")),
        ]:
            with self.subTest(platform=platform, target=target, expected=expected):
                options = wheel_stage.BuildOptions(target=target)
                assert wheel_stage.CLI_BINARIES == APPLICATION_BINARIES
                assert wheel_stage.EXPECTED_BINARIES == expected
                wheel = Path(f"pvisor_sandbox-1.2.3-py3-none-{platform}.whl")
                assert wheel_verify.expected_binaries(wheel) == expected
                command = wheel_stage._cargo_command(options)
                assert (
                    tuple(command[i + 1] for i, arg in enumerate(command) if arg == "--bin")
                    == APPLICATION_BINARIES
                )
                assert "pvisor-memory-pool" not in command

    def test_wheel_rejects_retired_tui_even_with_all_maintained_binaries(self):
        for platform in ["manylinux_2_28_x86_64", "macosx_11_0_arm64"]:
            with self.subTest(platform=platform):
                with workspace() as (tmp_path, resources):
                    wheel = tmp_path / f"pvisor_sandbox-1.2.3-py3-none-{platform}.whl"
                    _write_wheel(wheel, "1.2.3")
                    with zipfile.ZipFile(wheel, "a") as archive:
                        for name in (*wheel_verify.expected_binaries(wheel), "pvisor-tui"):
                            binary = zipfile.ZipInfo(f"pvisor_sandbox-1.2.3.data/scripts/{name}")
                            binary.external_attr = 0o100755 << 16
                            archive.writestr(binary, b"native binary")
                    with self.assertRaisesRegex(RuntimeError, "retired executable pvisor-tui"):
                        wheel_verify._wheel_contents(wheel)

    def test_wheel_rejects_retired_pool_even_with_all_maintained_binaries(self):
        for platform in ["manylinux_2_28_x86_64", "macosx_11_0_arm64"]:
            with self.subTest(platform=platform):
                with workspace() as (tmp_path, resources):
                    wheel = tmp_path / f"pvisor_sandbox-1.2.3-py3-none-{platform}.whl"
                    _write_wheel(wheel, "1.2.3")
                    with zipfile.ZipFile(wheel, "a") as archive:
                        for name in (*wheel_verify.expected_binaries(wheel), "pvisor-memory-pool"):
                            binary = zipfile.ZipInfo(f"pvisor_sandbox-1.2.3.data/scripts/{name}")
                            binary.external_attr = 0o100755 << 16
                            archive.writestr(binary, b"native binary")
                        if "macosx" in platform:
                            archive.writestr(
                                "pvisor_sandbox-1.2.3.data/scripts/libkrunfw.5.dylib", b"firmware"
                            )
                    with self.assertRaisesRegex(
                        RuntimeError, "retired executable pvisor-memory-pool"
                    ):
                        wheel_verify._wheel_contents(wheel)

    def test_install_smoke_uses_image_frontend_and_daemon(self):
        for platform in ["manylinux_2_28_x86_64", "macosx_11_0_arm64"]:
            with self.subTest(platform=platform):
                with ExitStack() as resources:
                    commands = []
                    wheel = Path(f"pvisor_sandbox-1.2.3-py3-none-{platform}.whl")
                    expected = wheel_verify.expected_binaries(wheel)

                    def create_environment(self, environment):
                        # Relocated standalone Python copies cannot find libpython on macOS.
                        assert self.symlinks
                        scripts = wheel_verify._installed_script_dir(environment)
                        scripts.mkdir(parents=True)
                        for name in expected:
                            executable = scripts / name
                            executable.write_bytes(b"binary")
                            executable.chmod(0o755)

                    def run(command, **kwargs):
                        commands.append([Path(command[0]).name, *command[1:]])
                        return "pvisor 1.2.3"

                    resources.enter_context(
                        mock.patch.object(
                            wheel_verify.venv.EnvBuilder, "create", create_environment
                        )
                    )
                    resources.enter_context(mock.patch.object(wheel_verify, "_run", run))
                    wheel_verify.install_smoke(wheel, "1.2.3")
                    for name in expected:
                        assert [name, "--version"] in commands
                        assert [name, "--help"] in commands
                    for command in ("build", "pull", "push", "inspect"):
                        assert ["pvisor", "image", command, "--help"] in commands
                    for command in ("run", "spawn", "replay"):
                        assert ["pvisor", command, "--help"] in commands
                    assert ["pvisor-daemon", "serve", "--help"] in commands
                    assert ["pvisor-daemon", "protocol"] in commands
                    assert not any(
                        "cache" in command
                        or "service" in command
                        or "pvisor-memory-pool" in command
                        for command in commands
                    )

    def test_acceptance_rejects_reused_execution_and_wrong_applied_bytes(self):
        # Exercise the acceptance oracle itself; these mocks are not VM evidence.
        for fault in (
            None,
            "same-execution",
            "wrong-apply",
            "strict-executed",
            "vm-start",
            "old-initial-review",
            "old-final-review",
            "old-live-status",
            "old-stopped-status",
            "wrong-refusal-code",
            "wrong-refusal-reason",
            "restored-write",
        ):
            with self.subTest(fault=fault), workspace() as (root, resources):
                executable = root / "pvisor"
                wheel = root / "pvisor.whl"
                executable.write_bytes(b"installed")
                wheel.write_bytes(b"wheel")
                directory = root / "acceptance"
                stage = directory / "stage"
                upper = root / "upper"
                upper.mkdir()
                counter = upper / "counter"
                state = {"execution": 0, "busy": True}

                class Process:
                    returncode = None

                    def __init__(self, command, **kwargs):
                        state["execution"] += 1
                        stage.mkdir(exist_ok=True)
                        (stage / "run.json").write_text("{}")
                        counter.write_text(str(1000 + state["execution"]))

                    def poll(self):
                        return self.returncode

                    def wait(self, **kwargs):
                        self.returncode = 0
                        return 0

                    def terminate(self):
                        self.returncode = -15

                    kill = terminate

                def run(command, **kwargs):
                    args = list(map(str, command))
                    code, output = 0, ""
                    if args[0] == "rustc":
                        pass
                    elif args[1] == "spawn":
                        code = 1 if "--strict" in args else 0 if "vm" in args else 7
                        if "--strict" in args and fault == "strict-executed":
                            (directory / "workspace/forbidden").touch()
                        if "vm" in args and fault == "vm-start":
                            code = 1
                            failed_stage = Path(args[args.index("--stage") + 1])
                            failed_stage.mkdir()
                            (failed_stage / "run-bundle.json").write_text(
                                json.dumps({"run": {"output": {"stderr": "VM startup error"}}})
                            )
                    elif args[1] == "status":
                        if state["execution"] == 2 and state["busy"]:
                            state["busy"] = False
                            return subprocess.CompletedProcess(
                                command, 1, "", "Error: Session operation already in progress: busy"
                            )
                        if "--review" in args:
                            old_review = (
                                fault == "old-initial-review" and state["execution"] == 0
                            ) or (fault == "old-final-review" and state["execution"] == 2)
                            output = json.dumps({"schema_version": 5 if old_review else 6})
                        else:
                            stopped = state["execution"] == 1 and state.get("suspended", False)
                            old_status = (fault == "old-live-status" and not stopped) or (
                                fault == "old-stopped-status" and stopped
                            )
                            output = json.dumps(
                                {
                                    "schema_version": 2 if old_status else 3,
                                    "run": {
                                        "run_id": "same-session",
                                        "execution_id": "same"
                                        if fault == "same-execution"
                                        else str(state["execution"]),
                                        "overlay": {"upper": str(upper)},
                                    },
                                }
                            )
                    elif args[1] == "suspend":
                        state["suspended"] = True
                        output = json.dumps({"checkpoint_id": "checkpoint"})
                    elif args[1] == "apply":
                        if "apply-stage" in args[2]:
                            (directory / "workspace/applied").write_bytes(
                                b"wrong" if fault == "wrong-apply" else b"reviewed wheel bytes"
                            )
                        else:
                            code, output = (
                                1 if fault == "wrong-refusal-code" else 3,
                                "apply: blocked\nblocker: composed read-only layers cannot be applied",
                            )
                            if fault == "wrong-refusal-reason":
                                output = "apply: blocked\nblocker: unrelated failure"
                            if fault == "restored-write":
                                (directory / "workspace/counter").write_text("unexpected")
                    return subprocess.CompletedProcess(command, code, output, "")

                resources.enter_context(mock.patch.object(wheel_verify.subprocess, "run", run))
                resources.enter_context(
                    mock.patch.object(wheel_verify.subprocess, "Popen", Process)
                )
                resources.enter_context(
                    mock.patch.object(
                        wheel_verify,
                        "accept_host_staging",
                        side_effect=lambda executable, directory, path, record: record(
                            "host-staging-first-run", 0, "PASS"
                        ),
                    )
                )
                log = root / "evidence/result.json"
                if fault:
                    expected_error = {
                        "same-execution": "cold restore did not preserve Session",
                        "wrong-apply": "apply did not publish the reviewed bytes",
                        "strict-executed": "strict admission failed",
                        "vm-start": "acceptance spawn returned",
                        "old-initial-review": "fresh VM did not stage its writes",
                        "old-final-review": "final review did not validate",
                        "old-live-status": "status omitted summary schema 3",
                        "old-stopped-status": "status omitted summary schema 3",
                        "wrong-refusal-code": "acceptance apply returned 1, expected 3",
                        "wrong-refusal-reason": "restored layered Session did not refuse",
                        "restored-write": "restored layered Session did not refuse",
                    }[fault]
                    with self.assertRaisesRegex(RuntimeError, expected_error):
                        wheel_verify.acceptance(executable, wheel, directory, {}, log)
                else:
                    wheel_verify.acceptance(executable, wheel, directory, {}, log)
                    evidence = json.loads(log.read_text())
                    self.assertEqual(
                        evidence["wheel_sha256"], wheel_verify.hashlib.sha256(b"wheel").hexdigest()
                    )
                    self.assertEqual(evidence["steps"][0]["step"], "host-staging-first-run")
                    self.assertEqual(evidence["steps"][-1]["step"], "vm-restore-stage-review")
                self.assertTrue(log.is_file())
                if fault == "vm-start":
                    retained = json.loads((log.parent / "apply-stage-run-bundle.json").read_text())
                    self.assertEqual(retained["run"]["output"]["stderr"], "VM startup error")

    def test_setuptools_excludes_stale_retired_and_unrelated_wheel_scripts(self):
        with workspace() as (tmp_path, resources):
            tree = ast.parse((ROOT / "setup.py").read_text())
            selector = ast.Module(
                body=[
                    node
                    for node in tree.body
                    if isinstance(node, ast.Assign)
                    or isinstance(node, ast.FunctionDef)
                    and node.name == "wheel_scripts"
                ],
                type_ignores=[],
            )
            namespace = {"Path": Path, "os": os, "__file__": str(tmp_path / "setup.py")}
            exec(compile(selector, "setup.py", "exec"), namespace)
            scripts = namespace["WHEEL_SCRIPTS"]
            scripts.mkdir(parents=True)
            payloads = {
                *APPLICATION_BINARIES,
                "pvisor-daemon",
                "libkrunfw.SOURCE",
            }
            for name in payloads | {
                "libkrunfw.5.dylib",
                "pvisor-memory-pool",
                "pvisor-cache",
                "pvisor-tui",
                "unrelated-binary",
            }:
                (scripts / name).write_bytes(b"payload")
            resources.enter_context(mock.patch.dict(os.environ))
            os.environ.pop("PVISOR_SETUP_SKIP_NATIVE_SCRIPTS", None)
            assert {Path(path).name for path in namespace["wheel_scripts"]()} == payloads
            assert (scripts / "pvisor-memory-pool").is_file()

    def test_native_build_cli_dispatch_and_profile_outputs(self):
        for selector, profile, binary in (
            (None, "dev", "pvisor"),
            ("--all", "release", "pvisor"),
            ("--daemon", "performance", "pvisor-daemon"),
            ("--shim", "dev", "containerd-shim-pvisor-v2"),
            ("--shim-vm", "release", "containerd-shim-pvisor-v2"),
        ):
            with self.subTest(component=selector), workspace() as (root, resources):
                source = root / "native"
                source.mkdir()
                (source / binary).write_bytes(b"executable")
                for name in ("libkrunfw.5.dylib", "libkrunfw.SOURCE"):
                    (source / name).write_bytes(name.encode())
                argv = [
                    "stage_wheel_binaries.py",
                    "--profile",
                    profile,
                    "--target-dir",
                    str(root / "output"),
                ]
                target = "x86_64-unknown-linux-musl"
                if selector:
                    argv.append(selector)
                    if selector in ("--all", "--daemon"):
                        argv.extend(("--target", target))
                else:
                    target = "aarch64-apple-darwin"
                    argv.extend(("--target", target))
                resources.enter_context(mock.patch.dict(os.environ, {}, clear=True))
                resources.enter_context(mock.patch.object(sys, "argv", argv))
                build = resources.enter_context(
                    mock.patch.object(wheel_stage, "_build", return_value={binary: source / binary})
                )
                all_build = resources.enter_context(
                    mock.patch.object(
                        wheel_stage, "_build_all", return_value={binary: source / binary}
                    )
                )
                daemon = resources.enter_context(
                    mock.patch.object(
                        wheel_stage, "_build_component", return_value={binary: source / binary}
                    )
                )
                wheel_stage.main()
                options = wheel_stage.BuildOptions(
                    target=target, profile=profile, target_dir=str(root / "output")
                )
                if selector == "--all":
                    all_build.assert_called_once_with(options)
                    build.assert_not_called()
                    daemon.assert_not_called()
                elif selector in ("--daemon", "--shim", "--shim-vm"):
                    daemon.assert_called_once_with(options, component=selector[2:])
                    build.assert_not_called()
                else:
                    build.assert_called_once_with(options)
                    daemon.assert_not_called()
                directory = root / "output" / ("debug" if profile == "dev" else profile)
                expected = {binary} if selector == "--shim" else {binary, "libkrunfw.SOURCE"}
                assert {path.name for path in directory.iterdir()} == expected
                for name in expected:
                    assert (directory / name).read_bytes() == (source / name).read_bytes()

    def test_native_build_cli_rejects_conflicting_components(self):
        for args in (
            ["--daemon", "--shim-vm"],
            ["--shim", "--shim-vm"],
            ["--shim", "--target", "aarch64-apple-darwin"],
            ["--shim-vm", "--target", "aarch64-apple-darwin"],
            ["--profile", "unknown"],
        ):
            with self.subTest(args=args), mock.patch.dict(os.environ, {}, clear=True):
                with (
                    mock.patch.object(sys, "argv", ["stage_wheel_binaries.py", *args]),
                    mock.patch.object(sys, "stderr"),
                ):
                    with self.assertRaises(SystemExit) as error:
                        wheel_stage.main()
                    assert error.exception.code == 2
