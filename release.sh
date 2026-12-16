#!/usr/bin/env bash
set -euo pipefail

usage() {
  echo "Usage: $0 <version> [remote]" >&2
  echo "Example: $0 2.0.0" >&2
  exit 1
}

if [[ $# -lt 1 || $# -gt 2 ]]; then
  usage
fi

version="${1#v}"
remote="${2:-origin}"
if [[ ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "Invalid version: $1 (expected X.Y.Z or vX.Y.Z)" >&2
  exit 1
fi
tag="v${version}"

if ! git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
  echo "Current directory is not a Git repository." >&2
  exit 1
fi

branch="$(git rev-parse --abbrev-ref HEAD)"
if [[ "$branch" == "HEAD" ]]; then
  echo "Detached HEAD is not supported; checkout a branch first." >&2
  exit 1
fi

if [[ -n "$(git status --porcelain --untracked-files=no)" ]]; then
  echo "Working tree has uncommitted changes; commit them before tagging." >&2
  exit 1
fi

if git rev-parse -q --verify "refs/tags/$tag" >/dev/null; then
  echo "Local tag $tag already exists." >&2
  exit 1
fi

if [[ -n "$(git ls-remote --tags "$remote" "refs/tags/$tag")" ]]; then
  echo "Remote tag $tag already exists on $remote." >&2
  exit 1
fi

git tag -a "$tag" -m "Release $tag"

if ! git push "$remote" "refs/heads/$branch" "refs/tags/$tag"; then
  git tag -d "$tag" >/dev/null
  echo "Push failed; deleted local tag $tag." >&2
  exit 1
fi

echo "Pushed tag $tag from branch $branch."
echo "Actions: https://github.com/asulada/linux_system_file_server/actions/workflows/release.yml"
