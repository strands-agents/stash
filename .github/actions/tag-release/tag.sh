#!/usr/bin/env bash
# Tags the pinned commit and creates its GitHub release, for the `tag-release`
# action. It reads GH_TOKEN, NEW_TAG, RELEASE_SHA, NOTES_FILE, LATEST, and
# ASSETS. `.github/scripts/test-release-actions.sh` tests it.
set -euo pipefail
# A run before this one may have pushed the tag. A tag on another commit is
# not this release, so the job stops.
tagged=$(git ls-remote --tags origin "refs/tags/$NEW_TAG" "refs/tags/$NEW_TAG^{}" | awk '{print $1}' | tail -n 1)
if [ -z "$tagged" ]; then
  git tag "$NEW_TAG" "$RELEASE_SHA"
  git push origin "refs/tags/$NEW_TAG"
elif [ "$tagged" != "$RELEASE_SHA" ]; then
  echo "::error::tag $NEW_TAG is on $tagged, not on $RELEASE_SHA"
  exit 1
fi
files=()
while IFS= read -r pattern; do
  [ -n "$pattern" ] || continue
  # The pattern is a glob, so the shell expands it here.
  # shellcheck disable=SC2206
  matched=($pattern)
  [ -e "${matched[0]}" ] || { echo "::error::no file matches $pattern"; exit 1; }
  files+=("${matched[@]}")
done <<< "$ASSETS"
# `gh release create` makes a draft, uploads the assets, and then publishes.
# A run that stops in the upload leaves the draft, so a later run uploads
# each asset again and publishes it.
draft=$(gh release view "$NEW_TAG" --json isDraft -q .isDraft 2> /dev/null || echo missing)
if [ "$draft" = missing ]; then
  gh release create "$NEW_TAG" ${files[@]+"${files[@]}"} \
    --verify-tag --title "$NEW_TAG" --notes-file "$NOTES_FILE" --latest="$LATEST"
elif [ "$draft" = true ]; then
  if [ ${#files[@]} -gt 0 ]; then
    gh release upload "$NEW_TAG" "${files[@]}" --clobber
  fi
  gh release edit "$NEW_TAG" --draft=false --latest="$LATEST"
fi
