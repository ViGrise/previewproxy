#!/usr/bin/env bash
# Prints the Markdown body of the GitHub Release for a version: a link to the
# release notes on the platform docs, the install and verify commands, and the
# changes since the previous release. Changes are grouped by Conventional Commit
# type and sorted by scope, with the author and pull request of each one. Merge
# commits and chore(release) commits are left out. A stable release compares
# with the previous stable release; a prerelease compares with the previous tag.
#
# The repository needs the full history and tags. GH_TOKEN (or a gh login) reads
# authors, pull request numbers and new contributors from the GitHub API, and
# GITHUB_REPOSITORY selects the repository (default: ViGrise/previewproxy).
# Needs bash 4 or later.
#
# Usage: scripts/release/notes.sh <version>
set -euo pipefail
if [[ $# -ne 1 ]]; then
  echo "usage: $0 <version>" >&2
  exit 2
fi

version="$1"
tag="v$version"
repo="${GITHUB_REPOSITORY:-ViGrise/previewproxy}"
image="ghcr.io/${repo,,}"
docs="https://platform.vigrise.com/docs/open-source-software/previewproxy"

git rev-parse --verify --quiet "refs/tags/$tag" >/dev/null || {
  echo "Tag $tag does not exist" >&2
  exit 1
}
exclude=()
[[ "$version" == *-* ]] || exclude=(--exclude 'v*-*')
previous="$(git describe --tags --abbrev=0 --match 'v[0-9]*' "${exclude[@]}" "$tag^")"

# The compare API maps each commit to the GitHub account that authored it. A
# commit whose email has no GitHub account shows its author name.
compare="$(gh api --paginate "repos/$repo/compare/$previous...$tag?per_page=100" \
  -q '.commits[] | "\(.sha)\t\(.author.login // "")"')"
declare -A authors=()
while IFS=$'\t' read -r sha login; do
  [[ -z "$sha" ]] || authors[$sha]="$login"
done <<<"$compare"

author() {
  local sha="$1"
  if [[ -n "${authors[$sha]:-}" ]]; then
    printf '@%s' "${authors[$sha]}"
  else
    git log -1 --format=%an "$sha"
  fi
}

# The pull request of a commit, or the short hash of a commit without one.
reference() {
  local sha="$1" number
  number="$(gh api "repos/$repo/commits/$sha/pulls" -q '.[0].number // empty')"
  if [[ -n "$number" ]]; then
    printf '#%s' "$number"
  else
    printf '%s' "${sha:0:7}"
  fi
}

# The groups of the Changes section, in display order.
change_groups=(
  "breaking|Breaking changes"
  "security|Security fixes"
  "feat|Features"
  "fix|Fixes"
  "perf|Performance"
  "deps|Dependency updates"
  "docs|Documentation"
  "other|Other changes"
)

declare -A groups=()
position=0
while IFS=$'\t' read -r sha subject; do
  type="other" scope="" bang="" description="$subject"
  if [[ "$subject" =~ ^([a-z]+)(\(([^\)]+)\))?(!)?:\ (.+)$ ]]; then
    type="${BASH_REMATCH[1]}" scope="${BASH_REMATCH[3]}" bang="${BASH_REMATCH[4]}"
    description="${BASH_REMATCH[5]}"
  fi
  [[ "$type($scope)" != "chore(release)" ]] || continue

  body="$(git log -1 --format=%B "$sha")"
  if [[ -n "$bang" || "$body" =~ (^|$'\n')BREAKING[\ -]CHANGE: ]]; then
    group="breaking"
  elif [[ "$type($scope)" == "fix(security)" ]]; then
    group="security"
  elif [[ "$scope" == "deps" ]]; then
    group="deps"
  else
    case "$type" in
      feat | fix | perf | docs) group="$type" ;;
      *) group="other" ;;
    esac
  fi

  ref="$(reference "$sha")"
  # Each entry starts with its scope and commit position as sort keys. "~"
  # sorts after every scope, so items without a scope come last.
  position=$((position + 1))
  groups[$group]+="${scope:-~}"$'\t'"$position"$'\t'"- ${scope:+**$scope:** }${description^} ($(author "$sha") $ref)"$'\n'
done < <(git log --no-merges --reverse --format='%H%x09%s' "$previous..$tag")

# GitHub's generated notes name the first-time contributors of the release.
generated="$(gh api -X POST "repos/$repo/releases/generate-notes" \
  -f tag_name="$tag" -f previous_tag_name="$previous" -q .body)"
new_contributors="$(grep -E '^\* @[^ ]+ made their first contribution in ' <<<"$generated" || true)"

if [[ -n "${groups[breaking]:-}" ]]; then
  cat <<EOF
> [!IMPORTANT]
> This release has breaking changes. Read [Before the upgrade]($docs/releases/${version%%-*}#before-the-upgrade) before you deploy.

EOF
fi
if [[ "$version" != *-* ]]; then
  echo "Read the [PreviewProxy $version release notes]($docs/releases/$version) for the main changes."
  echo
fi

cat <<EOF
## Install

\`\`\`bash
curl -fsSL https://raw.githubusercontent.com/$repo/$tag/install.sh | VERSION=$tag bash
\`\`\`

\`\`\`powershell
\$env:VERSION = '$tag'; irm https://raw.githubusercontent.com/$repo/$tag/install.ps1 | iex
\`\`\`

The container image for Linux amd64 and arm64 is \`$image:$version\`.

## Verify

The installation scripts check each download. For a file that you download by hand, get \`SHA256SUMS\` too and run:

\`\`\`bash
sha256sum --check --ignore-missing SHA256SUMS
\`\`\`

## Changes
EOF
for entry in "${change_groups[@]}"; do
  group="${entry%%|*}"
  [[ -n "${groups[$group]:-}" ]] || continue
  printf '\n### %s\n\n' "${entry#*|}"
  printf '%s' "${groups[$group]}" | LC_ALL=C sort -t $'\t' -k1,1 -k2,2n | cut -f3-
done

if [[ -n "$new_contributors" ]]; then
  printf '\n## New contributors\n\n%s\n' "$new_contributors"
fi
printf '\n**Full changelog**: https://github.com/%s/compare/%s...%s\n' "$repo" "$previous" "$tag"
