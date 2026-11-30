#!/usr/bin/env bash
# Checks the version of a release and pins its commit, for the `scan-release`
# action. It reads NEW_VERSION, SHA_INPUT, TAG_PREFIX, PACKAGE_PATH, and
# GITHUB_REF, and writes release_sha, prev_tag, and new_tag to GITHUB_OUTPUT.
# `.github/scripts/test-release-actions.sh` tests it.
set -euo pipefail

# The approval, the tag, and the upload trust the workflow file, so it
# must be the one on `main`.
if [ "$GITHUB_REF" != refs/heads/main ]; then
  echo "::error::run the release from main, not $GITHUB_REF"
  exit 1
fi

if ! [[ "$NEW_VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "::error::version '$NEW_VERSION' is not MAJOR.MINOR.PATCH with no 'v'"
  exit 1
fi

if [ -n "$SHA_INPUT" ]; then
  RELEASE_SHA=$(git rev-parse --verify "$SHA_INPUT^{commit}" 2>/dev/null) || {
    echo "::error::sha '$SHA_INPUT' is not a commit"
    exit 1
  }
  if ! git merge-base --is-ancestor "$RELEASE_SHA" origin/main; then
    echo "::error::sha $RELEASE_SHA is not on main"
    exit 1
  fi
else
  RELEASE_SHA=$(git rev-parse origin/main)
fi

PREV_TAG=$(git tag --list "${TAG_PREFIX}*" --sort=-v:refname | head -n 1)
if [ -z "$PREV_TAG" ]; then
  echo "::error::no tag matches ${TAG_PREFIX}*; push a baseline tag first (docs/design/releasing.md)"
  exit 1
fi
PREV_VERSION="${PREV_TAG#"$TAG_PREFIX"}"
NEW_TAG="${TAG_PREFIX}${NEW_VERSION}"
if ! [[ "$PREV_VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "::error::the newest tag $PREV_TAG has no MAJOR.MINOR.PATCH version"
  exit 1
fi

# The next version is one step up from the newest tag.
IFS=. read -r MAJOR MINOR PATCH <<< "$PREV_VERSION"
VALID="$((MAJOR + 1)).0.0 $MAJOR.$((MINOR + 1)).0 $MAJOR.$MINOR.$((PATCH + 1))"
case " $VALID " in
  *" $NEW_VERSION "*) ;;
  *)
    echo "::error::version $NEW_VERSION is not one step up from $PREV_VERSION (one of: $VALID)"
    exit 1
    ;;
esac

# A package of one folder counts only the commits that change it.
paths=()
if [ -n "$PACKAGE_PATH" ]; then paths=(-- "$PACKAGE_PATH"); fi
COUNT=$(git rev-list --count "$PREV_TAG..$RELEASE_SHA" ${paths[@]+"${paths[@]}"})
if [ "$COUNT" = 0 ]; then
  echo "::error::no commit changes ${PACKAGE_PATH:-the repository} between $PREV_TAG and $RELEASE_SHA"
  exit 1
fi

{
  echo "release_sha=$RELEASE_SHA"
  echo "prev_tag=$PREV_TAG"
  echo "new_tag=$NEW_TAG"
} >> "$GITHUB_OUTPUT"

{
  echo "### Release scan"
  echo ""
  echo "| | |"
  echo "|---|---|"
  echo "| Previous tag | \`$PREV_TAG\` |"
  echo "| Proposed tag | \`$NEW_TAG\` |"
  echo "| Pinned commit | \`$RELEASE_SHA\` |"
  echo "| Commits since the previous tag | **$COUNT** |"
} >> "$GITHUB_STEP_SUMMARY"
