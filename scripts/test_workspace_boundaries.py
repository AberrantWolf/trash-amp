"""Enforce workspace crate-layer boundaries and dependency invariants."""

from pathlib import Path
import tomllib
import unittest

ROOT = Path(__file__).resolve().parent.parent

FORBIDDEN_DEPS = {
    "amp-core": {
        "slint",
        "rusqlite",
        "souvlaki",
        "cpal",
        "amp-library",
        "amp-audio",
        "amp-app",
        "amp-collector",
        "amp-apple-library",
        "amp-media",
        "amp-ui",
    },
    "amp-audio": {
        "slint",
        "souvlaki",
        "rusqlite",
        "amp-app",
        "amp-collector",
        "amp-media",
        "amp-ui",
    },
    "amp-app": {
        "slint",
        "souvlaki",
        "amp-collector",
        "amp-apple-library",
        "amp-media",
        "amp-ui",
    },
    "amp-collector": {
        "slint",
        "amp-ui",
    },
    "amp-media": {
        "slint",
        "amp-ui",
    },
}


def crate_direct_deps(crate_dir: Path) -> set[str]:
    manifest = tomllib.loads((crate_dir / "Cargo.toml").read_text(encoding="utf-8"))
    deps: set[str] = set()
    for section in ("dependencies", "build-dependencies"):
        deps.update(manifest.get(section, {}).keys())
    for target in manifest.get("target", {}).values():
        for section in ("dependencies", "build-dependencies"):
            deps.update(target.get(section, {}).keys())
    return deps


class WorkspaceBoundariesTest(unittest.TestCase):
    def test_crate_layer_boundaries(self) -> None:
        for crate, forbidden in FORBIDDEN_DEPS.items():
            deps = crate_direct_deps(ROOT / "crates" / crate)
            violations = sorted(deps & forbidden)
            self.assertEqual(
                violations,
                [],
                f"{crate} must not depend on forbidden crates: {violations}",
            )

    def test_junk_libs_share_single_revision(self) -> None:
        manifest = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
        workspace_deps = manifest.get("workspace", {}).get("dependencies", {})
        revs = {
            name: spec["rev"]
            for name, spec in workspace_deps.items()
            if name.startswith("junk-libs-") and isinstance(spec, dict) and "rev" in spec
        }
        self.assertTrue(revs, "Expected junk-libs-* workspace dependencies")
        unique_revs = set(revs.values())
        self.assertEqual(
            len(unique_revs),
            1,
            f"All junk-libs-* workspace dependencies must share one git rev, found: {revs}",
        )

    def test_collector_crates_share_single_revision(self) -> None:
        manifest = tomllib.loads(
            (ROOT / "crates" / "amp-collector" / "Cargo.toml").read_text(encoding="utf-8")
        )
        revs = {}
        for section in ("dependencies", "dev-dependencies"):
            for name, spec in manifest.get(section, {}).items():
                if name.startswith("collector-") and isinstance(spec, dict) and "rev" in spec:
                    revs[name] = spec["rev"]
        self.assertTrue(revs, "Expected collector-* dependencies in amp-collector")
        unique_revs = set(revs.values())
        self.assertEqual(
            len(unique_revs),
            1,
            f"All collector-* dependencies must share one git rev, found: {revs}",
        )


if __name__ == "__main__":
    unittest.main()
