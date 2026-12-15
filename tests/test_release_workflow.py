"""The release is *build once, promote by digest* (`.github/workflows/release.yml`).

`build.yml` builds, smoke-tests, signs and publishes the images once per
commit on `main` — the core, the lean stack, the workbench stack and the
voice sidecar; the dev lane deploys and validates the digests it consumes; a
`v*` tag then retags the same digests (the release itself signs nothing).
These tests pin the shape that makes that true, because each property is one
innocent-looking
edit away from quietly going back to "a release rebuilds something the dev
lane never ran".
"""

from __future__ import annotations

import re
from pathlib import Path

import pytest

from check_workflow_policy import parse_workflow, timeout_problems

ROOT = Path(__file__).resolve().parents[1]
WORKFLOWS = ROOT / ".github" / "workflows"
RELEASE = WORKFLOWS / "release.yml"
BUILD = WORKFLOWS / "build.yml"
DRY_RUN = WORKFLOWS / "release-dry-run.yml"

pytestmark = pytest.mark.skipif(
    not RELEASE.is_file(), reason="workflows are absent from the core-only test image"
)

IMAGES = ("IMAGE", "STACK_IMAGE", "STACK_WORKBENCH_IMAGE", "VOICE_IMAGE")


def _release() -> str:
    return RELEASE.read_text(encoding="utf-8")


def _dry_run() -> str:
    return DRY_RUN.read_text(encoding="utf-8")


def _dry_run_code() -> str:
    """The dry run without its comments: they name what it deliberately omits."""
    return "\n".join(
        line for line in _dry_run().splitlines() if not line.lstrip().startswith("#")
    )


def _group(pattern: str, text: str, flags: int = 0) -> str:
    match = re.search(pattern, text, flags)
    assert match, pattern
    return match.group(1)


def _job_block_in(text: str, job_id: str, path: str) -> str:
    match = re.search(
        rf"^  {re.escape(job_id)}:\n(.*?)(?=^  [A-Za-z0-9_-]+:\n|\Z)", text, re.M | re.S
    )
    assert match, f"{path} has no job {job_id!r}"
    return match.group(1)


def _job_block(text: str, job_id: str) -> str:
    return _job_block_in(text, job_id, "release.yml")


def test_release_builds_no_image() -> None:
    text = _release()
    assert "docker/build-push-action" not in text
    assert "VOGT_PRODUCT_VERSION=" not in text
    jobs = {job.job_id for job in parse_workflow(str(RELEASE), text).jobs}
    # The build prerequisites went with the builds: nothing here needs a base.
    assert "base-images" not in jobs
    assert "pod-base" not in jobs
    assert {
        "validate-release",
        "distribution",
        "build-run",
        "promote",
        "release-pair",
        "android",
        "github-release",
    } <= jobs


def test_every_release_job_times_out_on_a_self_hosted_runner() -> None:
    text = _release()
    workflow = parse_workflow(str(RELEASE), text)
    assert timeout_problems(workflow) == []
    for line in text.splitlines():
        if line.strip().startswith("runs-on:"):
            assert "self-hosted" in line


def test_the_images_promoted_are_the_ones_build_yml_publishes() -> None:
    release, build = _release(), BUILD.read_text(encoding="utf-8")
    for name in IMAGES:
        pattern = rf"^  {name}: (\S+)$"
        assert _group(pattern, release, re.M) == _group(pattern, build, re.M)
    # build.yml tags a main commit `sha-<7>` (metadata-action `type=sha`);
    # the release finds the digest by exactly that tag.
    assert build.count("type=sha,enable=${{ github.ref == 'refs/heads/main' }}") == 4
    assert "BUILD_TAG_PREFIX: sha-" in release
    assert 'BUILD_TAG_SHA_LENGTH: "7"' in release


def test_the_build_run_gate_names_build_yml_jobs_that_exist() -> None:
    build_names = {
        job.name
        for job in parse_workflow(str(BUILD), BUILD.read_text(encoding="utf-8")).jobs
    }
    block = _job_block(_release(), "build-run")
    required = _group(r"REQUIRED_JOBS: \|\n((?:\s{12}.+\n)+)", block)
    names = [line.strip() for line in required.splitlines() if line.strip()]
    assert len(names) == 4
    assert set(names) <= build_names, set(names) - build_names
    assert "actions/workflows/build.yml/runs?head_sha=" in block
    assert "branch=main" in block


def test_promotion_checks_then_retags_by_digest_and_never_signs() -> None:
    block = _job_block(_release(), "promote")
    # The digest is found by build.yml's sha- tag and must carry the SBOM and
    # provenance attestations; a digest without them is not promoted.
    assert "{{json .${kind}}}" in block and "SBOM Provenance" in block
    # Registry-side retag of the digest, re-checked afterwards.
    # `--prefer-index=false` keeps buildx from wrapping a single manifest in
    # a new index: the deployment's gate compares these digests exactly.
    assert "docker buildx imagetools create --prefer-index=false" in block
    assert '"${args[@]}" "${repo}@${digest}"' in block
    assert 'if [ "$got" != "$digest" ]; then' in block
    assert 'tags="$version ${version%.*} latest"' in block
    # Image signing was dropped: nothing in the release signs, and the job
    # needs no OIDC token for it.
    assert "cosign" not in block
    assert "id-token: write" not in block
    # No silent fallback: the failure is an error, not a rebuild.
    assert "Nothing is rebuilt" in block


def test_release_signs_nothing() -> None:
    text = _release()
    assert "cosign" not in text
    assert "sigstore" not in text


def test_the_manifest_records_the_source_and_every_digest() -> None:
    block = _job_block(_release(), "github-release")
    assert '"vogt-release-manifest.v1"' in block
    for key in (
        "source_sha:",
        "image_digests:",
        "release_tags:",
        "promotion:",
        'method: "build-once-promote-by-digest"',
        "rebuilt: false",
        "build_run_id:",
    ):
        assert key in block, key
    for need in ("build-run", "promote", "android", "release-pair"):
        assert need in _group(r"needs: \[(.*)\]", block)


def test_the_android_shell_is_still_built_at_tag_time() -> None:
    block = _job_block(_release(), "android")
    assert "./gradlew assembleRelease" in block
    assert "apksigner" in block


def test_core_and_stack_are_built_once_and_tagged_after_smoke() -> None:
    """WI-1649: one push-by-digest build, smoke that digest, then tag and sign.

    A second build-push of the same image would put bytes on a tag that the
    smoke never ran, which is the failure this shape exists to remove.
    """
    build = BUILD.read_text(encoding="utf-8")
    image = _job_block(build, "image")
    stack = _job_block(build, "stack-image")
    assert image.count("docker/build-push-action") == 1
    assert "push-by-digest=true" in image
    assert "docker pull" in image and "${IMAGE}@${DIGEST}" in image
    assert image.index("docker pull") < image.index("imagetools create")
    assert "cosign" not in build
    assert "docker/build-push-action" not in stack
    assert ".github/stack-bake.hcl" in stack
    # The shipped gitguard target was removed with Klaudia; the stack now
    # smoke-tests the merged image directly after its single bake.
    assert "gitguard" not in stack
    bake = (ROOT / ".github" / "stack-bake.hcl").read_text(encoding="utf-8")
    assert 'target "stack"' in bake
    assert "push-by-digest=true" in bake
    assert "gitguard" not in bake
    # The bake's cache ref is a variable. The job must set it, or cache-from
    # and cache-to are an empty registry ref and the stack cache is lost.
    assert "CACHE_REF:" in stack
    assert ":stack-${{ github.ref_name }}" in stack
    # metadata-action labels are newline-separated. Splitting them on comma
    # keeps only the first line.
    assert "IFS=','" not in stack
    assert "read -r pair" in stack
    assert "mode=min" in bake
    # The retention workflow already prunes the untagged orphan a failed
    # smoke leaves. vogt and vogt-stack are in the package list it sweeps.
    retention = (WORKFLOWS / "ghcr-retention.yml").read_text(encoding="utf-8")
    assert "vogt vogt-stack" in retention


def test_the_dry_run_publishes_nothing() -> None:
    """A dry run on a PR has no credential, so it must not be able to publish."""
    text = _dry_run_code()
    for forbidden in (
        "secrets.",
        "docker/login-action",
        "packages: write",
        "id-token",
        "cosign",
        "docker/build-push-action",
        "docker push",
        "--push",
        "imagetools create",
    ):
        assert forbidden not in text, forbidden


def test_the_dry_run_runs_on_release_inputs_and_nightly() -> None:
    text = _dry_run()
    workflow = parse_workflow(str(DRY_RUN), text)
    assert {"pull_request", "schedule", "workflow_dispatch"} <= workflow.events
    # A nightly run on main is what catches drift that no PR touches.
    assert re.search(r'^\s+schedule:\n\s+- cron: "0 3 \* \* \*"$', text, re.M)
    for path in (
        ".github/workflows/release.yml",
        ".github/workflows/build.yml",
        "Dockerfile",
        "engine/Dockerfile",
        "engine/Dockerfile.pod",
        "pyproject.toml",
        "uv.lock",
        "scripts/check_product_version.py",
    ):
        assert f'      - "{path}"' in text, path


def test_every_dry_run_job_times_out_on_a_self_hosted_runner() -> None:
    text = _dry_run()
    workflow = parse_workflow(str(DRY_RUN), text)
    assert timeout_problems(workflow) == []
    for line in text.splitlines():
        if line.strip().startswith("runs-on:"):
            # The ARC classes ci-small and rust-unpriv are self-hosted but
            # are selected by their own label alone.
            assert any(
                label in line for label in ("self-hosted", "ci-small", "rust-unpriv")
            )


def test_the_dry_run_builds_this_tree_and_never_a_published_core() -> None:
    block = _job_block_in(_dry_run(), "build", "release-dry-run.yml")
    # The core is built here and consumed by tag, so the stack is exercised
    # against this checkout rather than a core already in the registry.
    assert "docker build -f Dockerfile -t vogt-dry-run-core ." in block
    assert "--build-arg CORE_IMAGE=vogt-dry-run-core" in block
    assert "--build-arg VOGT_PRODUCT_VERSION=dry-run" in block
    # Both halves are started, which is what caught the unrunnable releases.
    assert "docker run --rm --entrypoint vogt vogt-dry-run-stack --version" in block
    assert "docker run --rm --entrypoint vogt-engine vogt-dry-run-stack --help" in block
