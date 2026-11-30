#!/usr/bin/env bash
# Tests the scripts of the `scan-release` and `tag-release` actions in scratch
# git repositories, with a local remote and a stand-in `gh`. `ci.yml` runs it.
set -uo pipefail

repo=$(cd "$(dirname "$0")/../.." && pwd)
scan="$repo/.github/actions/scan-release/scan.sh"
tag="$repo/.github/actions/tag-release/tag.sh"
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT

pass=0
fail=0
report() { # name, then 0 for a pass
  if [ "$2" = 0 ]; then
    pass=$((pass + 1)); echo "ok   $1"
  else
    fail=$((fail + 1)); echo "FAIL $1"
  fi
}

git init -q --bare "$root/remote.git"
git clone -q "$root/remote.git" "$root/work" 2> /dev/null
cd "$root/work" || exit 2
git config user.email test@example.com
git config user.name test
git commit -q --allow-empty -m "feat: one" && git push -q origin HEAD:main
git tag v0.1.9 && git push -q origin v0.1.9
mkdir pkg && echo a > pkg/a && git add pkg && git commit -q -m "feat(pkg): add a" && git push -q origin HEAD:main
git tag pkg-v0.1.0
git commit -q --allow-empty -m "fix: two" && git push -q origin HEAD:main
git checkout -q -b side && git commit -q --allow-empty -m side && side=$(git rev-parse HEAD) && git checkout -q -
git fetch -q origin
main=$(git rev-parse origin/main)

# scan: name, ok or err, version, sha, prefix, path, ref, and text that the
# output must hold.
scan_case() {
  local out summary result code got
  out=$(mktemp) summary=$(mktemp)
  result=$(NEW_VERSION=$3 SHA_INPUT=$4 TAG_PREFIX=$5 PACKAGE_PATH=$6 GITHUB_REF=$7 \
    GITHUB_OUTPUT=$out GITHUB_STEP_SUMMARY=$summary bash "$scan" 2>&1)
  code=$?
  got=err; [ "$code" = 0 ] && got=ok
  [ "$got" = "$2" ] && grep -q -- "$8" <<< "$result$(cat "$out")"
  report "scan: $1" $?
}
m=refs/heads/main
scan_case "a minor step"                 ok  0.2.0      ""      v      ""  "$m" "new_tag=v0.2.0"
scan_case "a patch step"                 ok  0.1.10     ""      v      ""  "$m" "prev_tag=v0.1.9"
scan_case "a major step"                 ok  1.0.0      ""      v      ""  "$m" "new_tag=v1.0.0"
scan_case "pins the head of main"        ok  0.2.0      ""      v      ""  "$m" "release_sha=$main"
scan_case "pins a given commit"          ok  0.2.0      "$main" v      ""  "$m" "release_sha=$main"
scan_case "refuses a skipped minor"      err 0.3.0      ""      v      ""  "$m" "one step up"
scan_case "refuses the same version"     err 0.1.9      ""      v      ""  "$m" "one step up"
scan_case "refuses a lower version"      err 0.1.8      ""      v      ""  "$m" "one step up"
scan_case "refuses a leading v"          err v0.2.0     ""      v      ""  "$m" "MAJOR.MINOR.PATCH"
scan_case "refuses two numbers"          err 0.2        ""      v      ""  "$m" "MAJOR.MINOR.PATCH"
scan_case "refuses a prerelease"         err 0.2.0-rc.1 ""      v      ""  "$m" "MAJOR.MINOR.PATCH"
scan_case "refuses a run off main"       err 0.2.0      ""      v      ""  refs/heads/side "from main"
scan_case "refuses a commit off main"    err 0.2.0      "$side" v      ""  "$m" "is not on main"
scan_case "refuses a name of no commit"  err 0.2.0      nope    v      ""  "$m" "is not a commit"
scan_case "refuses with no baseline tag" err 0.1.0      ""      other-v ""  "$m" "push a baseline tag"
scan_case "takes the tag of its prefix"  ok  0.1.1      ""      pkg-v  ""  "$m" "new_tag=pkg-v0.1.1"
scan_case "refuses a folder with no new commit" err 0.1.1 "" pkg-v pkg "$m" "no commit changes pkg"
echo b > pkg/b && git add pkg && git commit -q -m "fix(pkg): add b" && git push -q origin HEAD:main && git fetch -q origin
scan_case "takes a folder with a new commit" ok 0.1.1 "" pkg-v pkg "$m" "new_tag=pkg-v0.1.1"
git tag v0.1.10 origin/main
scan_case "refuses no commit since the tag" err 0.1.11 "" v "" "$m" "no commit changes the repository"
git tag -d v0.1.10 > /dev/null

# tag: a stand-in `gh` keeps each release as a file.
mkdir "$root/bin" "$root/releases"
cat > "$root/bin/gh" << 'EOF'
#!/usr/bin/env bash
echo "gh $*" >> "$GH_LOG"
# Each file holds `true` for a draft release, and `false` for a published one.
if [ "$1 $2" = "release view" ]; then [ -f "$GH_STATE/$3" ] && cat "$GH_STATE/$3"; exit; fi
if [ "$1 $2" = "release create" ]; then echo false > "$GH_STATE/$3"; fi
if [ "$1 $2" = "release edit" ]; then echo false > "$GH_STATE/$3"; fi
EOF
chmod +x "$root/bin/gh"
sha=$(git rev-parse HEAD)
mkdir -p dist && touch dist/stash-a.tar.gz dist/stash-a.tar.gz.sha256 dist/install.sh && echo notes > notes.md
tag_run() { # tag, latest, assets, commit
  : > "$root/gh.log"
  PATH="$root/bin:$PATH" GH_LOG=$root/gh.log GH_STATE=$root/releases GH_TOKEN=x \
    NEW_TAG=$1 RELEASE_SHA=$4 NOTES_FILE=notes.md LATEST=$2 ASSETS=$3 bash "$tag" 2>&1
}

tag_run v0.2.0 true 'dist/*' "$sha" > /dev/null
if [ "$(git ls-remote origin refs/tags/v0.2.0 | cut -f1)" = "$sha" ]; then pushed=0; else pushed=1; fi
report "tag: pushes the tag on the pinned commit" "$pushed"
grep -q "release create v0.2.0 dist/install.sh dist/stash-a.tar.gz dist/stash-a.tar.gz.sha256 --verify-tag --title v0.2.0 --notes-file notes.md --latest=true" "$root/gh.log"
report "tag: attaches each asset, and marks the release latest" $?

tag_run v0.2.0 true 'dist/*' "$sha" > /dev/null
code=$?
[ "$code" = 0 ] && ! grep -qE "release (create|upload|edit)" "$root/gh.log"
report "tag: a second run succeeds and leaves the published release as it is" $?

out=$(tag_run v0.2.0 true 'nothing/*' "$sha")
code=$?
[ "$code" != 0 ] && grep -q "no file matches nothing/\*" <<< "$out"
report "tag: a glob that matches no file fails also when the release exists" $?

tag_run pkg-v0.1.1 false '' "$sha" > /dev/null
code=$?
[ "$code" = 0 ] && grep -q "release create pkg-v0.1.1 --verify-tag --title pkg-v0.1.1 --notes-file notes.md --latest=false" "$root/gh.log"
report "tag: no assets, and a release that is not the latest" $?

out=$(tag_run v0.3.0 true 'nothing/*' "$sha")
code=$?
[ "$code" != 0 ] && grep -q "no file matches nothing/\*" <<< "$out"
report "tag: a glob that matches no file fails" $?

git tag v0.4.0 "$side" && git push -q origin v0.4.0
out=$(tag_run v0.4.0 true 'dist/*' "$sha")
code=$?
[ "$code" != 0 ] && grep -q "is on $side, not on $sha" <<< "$out" && ! grep -q "release create" "$root/gh.log"
report "tag: a tag of the same name on another commit fails" $?

echo true > "$root/releases/v0.6.0"
tag_run v0.6.0 true 'dist/*' "$sha" > /dev/null
code=$?
[ "$code" = 0 ] && ! grep -q "release create" "$root/gh.log" \
  && grep -q "release upload v0.6.0 dist/install.sh dist/stash-a.tar.gz dist/stash-a.tar.gz.sha256 --clobber" "$root/gh.log" \
  && grep -q "release edit v0.6.0 --draft=false --latest=true" "$root/gh.log"
report "tag: a draft that a stopped run left gets each asset again and is published" $?

git tag -a -m annotated v0.5.0 "$sha" && git push -q origin v0.5.0
tag_run v0.5.0 true '' "$sha" > /dev/null
report "tag: an annotated tag on the pinned commit is this release" $?

echo "passed=$pass failed=$fail"
[ "$fail" = 0 ]
