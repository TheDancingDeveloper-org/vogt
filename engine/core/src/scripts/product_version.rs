//! Product version consistency check in Rust.
//!
//! Every user-facing manifest must carry one version. The optional first
//! argument is the version the caller expects `engine/core/Cargo.toml` to hold.

use std::path::Path;

/// Check the checkout at `root`. `expected` is the version the caller claims.
pub fn run(root: &Path, expected: Option<&str>) -> Result<(), String> {
    let manifest = std::fs::read_to_string(root.join("engine/core/Cargo.toml"))
        .map_err(|err| format!("engine/core/Cargo.toml: {err}"))?;
    let version = toml_version(&manifest)
        .ok_or_else(|| "engine/core/Cargo.toml has no package.version".to_string())?;
    if let Some(expected) = expected {
        if version != expected {
            return Err(format!(
                "engine/core/Cargo.toml version {version} does not match expected {expected}"
            ));
        }
    }
    for relative in ["web/package.json", "mobile/package.json"] {
        let text = std::fs::read_to_string(root.join(relative))
            .map_err(|err| format!("{relative}: {err}"))?;
        if json_version(&text) != Some(version) {
            return Err(format!(
                "{relative} disagrees with product version {version}"
            ));
        }
    }
    let build = std::fs::read_to_string(root.join(".github/workflows/build.yml"))
        .map_err(|err| format!("build.yml: {err}"))?;
    // CI reads the version from engine/core/Cargo.toml into this step output and passes
    // it on; a literal here would let the build drift from the manifest.
    if !build.contains("VOGT_PRODUCT_VERSION=${{ steps.product-version.outputs.version }}") {
        return Err(
            "dev build does not read the product version from engine/core/Cargo.toml".to_string(),
        );
    }
    let release = std::fs::read_to_string(root.join(".github/workflows/release.yml"))
        .map_err(|err| format!("release.yml: {err}"))?;
    if release.contains("docker/build-push-action") || release.contains("VOGT_PRODUCT_VERSION=") {
        return Err("tagged release must promote build.yml's images, not rebuild them".to_string());
    }
    if !release.contains("docker buildx imagetools create") {
        return Err("tagged release does not promote build.yml's images by digest".to_string());
    }
    let product = std::fs::read_to_string(root.join("engine/server/src/product.rs"))
        .map_err(|err| format!("product.rs: {err}"))?;
    if !product.contains("\"local/dev\"") {
        return Err("engine local/dev fallback is missing".to_string());
    }
    let core = std::fs::read_to_string(root.join("engine/core/src/main.rs"))
        .map_err(|err| format!("main.rs: {err}"))?;
    // The core names no version of its own: an image build passes VOGT_VERSION,
    // and a local build says `unknown` rather than a stale literal.
    if !core.contains("_ => \"unknown\"") {
        return Err("vogt-core VERSION must not hard-code a product version".to_string());
    }
    Ok(())
}

/// The value of `version = "…"` under `[package]`. A line scan, not a TOML
/// parser: the field is one quoted string on its own line.
fn toml_version(text: &str) -> Option<&str> {
    let mut in_package = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            in_package = trimmed == "[package]";
            continue;
        }
        if in_package {
            if let Some(rest) = trimmed.strip_prefix("version") {
                let rest = rest.trim().strip_prefix('=')?.trim();
                return rest.strip_prefix('"')?.strip_suffix('"');
            }
        }
    }
    None
}

/// The top-level `"version"` string of a package.json. Good enough for the
/// two manifests, which put it on its own line.
fn json_version(text: &str) -> Option<&str> {
    for line in text.lines() {
        let trimmed = line.trim().trim_end_matches(',');
        if let Some(rest) = trimmed.strip_prefix("\"version\"") {
            let rest = rest.trim().strip_prefix(':')?.trim();
            return rest.strip_prefix('"')?.strip_suffix('"');
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_version_under_package() {
        let text =
            "[dependencies]\nversion = \"no\"\n\n[package]\nname = \"vogt-core\"\nversion = \"1.2.3\"\n";
        assert_eq!(toml_version(text), Some("1.2.3"));
    }

    #[test]
    fn reads_a_package_json_version() {
        assert_eq!(
            json_version("{\n  \"name\": \"web\",\n  \"version\": \"1.2.3\",\n}\n"),
            Some("1.2.3")
        );
    }

    #[test]
    fn this_checkout_agrees_with_itself() {
        // No expected version: the test must survive a version bump. It reads
        // the checkout the crate was compiled from, which is the tree under test.
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        run(&root, None).expect("this checkout's version is consistent");
    }
}
