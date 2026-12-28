#!/bin/sh
set -e

# ── The version is in the root Cargo.toml, and every crate inherits it ──
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
if [ -z "$VERSION" ]; then
  echo "ERROR: could not read version from Cargo.toml"
  exit 1
fi
# The crates depend on each other at the same version.
if grep '^spider.*path = "crates/' Cargo.toml | grep -vF "version = \"${VERSION}\""; then
  echo "ERROR: set these [workspace.dependencies] to ${VERSION}"
  exit 1
fi
for file in packages/python/Cargo.toml packages/python/pyproject.toml packages/node/Cargo.toml packages/node/package.json; do
  if ! grep -qE "^ *\"?version\"?( =|:) \"${VERSION}\"" "$file"; then
    echo "ERROR: ${file} is not at ${VERSION}"
    exit 1
  fi
done
echo "Publishing workspace at v${VERSION}"

# ── Publish in dependency order ──
for crate in spider_agent_types spider_agent_html spider_agent; do
  cargo publish -p "$crate"
done
for crate in spider spider_cli spider_utils spider_worker spider_mcp; do
  cargo publish --no-verify -p "$crate"
done

git push

# ── Tag the release ──
# Pushing v${VERSION} runs .github/workflows/release.yml, which creates the
# GitHub release. Packagers (e.g. conda-forge) fetch the tag tarball.
TAG="v${VERSION}"
if git ls-remote --exit-code --tags origin "refs/tags/${TAG}" >/dev/null 2>&1; then
  echo "Tag ${TAG} already on origin, skipping"
else
  if ! git rev-parse -q --verify "refs/tags/${TAG}" >/dev/null; then
    git tag -a "${TAG}" -m "${TAG}"
  fi
  git push origin "refs/tags/${TAG}"
fi
