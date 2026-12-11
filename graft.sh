#!/usr/bin/env bash
# Manages the Laravel PHP app this app serves, which lives in its own repo
# and is pinned by commit in graft.lock. Its code goes in .php-app/.
#
#   ./graft.sh fetch          check out the locked commit in .php-app (build.sh runs this)
#   ./graft.sh update [ref]   lock the branch head (or a commit, tag or branch) and fetch it
#   ./graft.sh use <path>     serve a local working copy instead, to try unmerged PHP work
#   ./graft.sh status         show the lock and what .php-app holds
#
# A private PHP repo needs a token that can read it, in GRAFT_GITHUB_TOKEN
# (or GITHUB_TOKEN).
set -euo pipefail
cd "$(dirname "$0")"

lock=graft.lock
dir=.php-app

value() { sed -n "s/^$1[[:space:]]*=[[:space:]]*[\"']\\(.*\\)[\"'][[:space:]]*$/\\1/p" "$lock" | head -1; }

git_auth() {
	local token=${GRAFT_GITHUB_TOKEN:-${GITHUB_TOKEN:-}}
	if [ -n "$token" ]; then
		git -c credential.helper= -c "http.extraHeader=Authorization: Basic $(printf 'x-access-token:%s' "$token" | base64 -w0)" "$@"
	else
		git "$@"
	fi
}

# Resolves a branch, tag or commit in the PHP repo to a full commit hash.
resolve() {
	local repository=$1 ref=$2
	if [[ $ref =~ ^[0-9a-f]{40}$ ]]; then
		echo "$ref"
		return
	fi
	local sha
	sha=$(git_auth ls-remote "$repository" "refs/heads/$ref" "refs/tags/$ref^{}" "refs/tags/$ref" | head -1 | cut -f1)
	[ -n "$sha" ] || { echo "graft: $ref not found in $repository" >&2; exit 1; }
	echo "$sha"
}

fetch() {
	if [ -L "$dir" ]; then
		echo "graft: $dir points at $(readlink "$dir") (./graft.sh use); not fetching"
		return
	fi
	local repository commit
	repository=$(value repository)
	commit=$(value commit)
	[ -n "$repository" ] && [ -n "$commit" ] || { echo "graft: $lock needs repository and commit" >&2; exit 1; }

	if [ -d "$dir/.git" ] && [ "$(git -C "$dir" rev-parse HEAD 2>/dev/null)" = "$commit" ]; then
		return
	fi
	mkdir -p "$dir"
	[ -d "$dir/.git" ] || git -C "$dir" init -q
	git -C "$dir" remote remove origin 2>/dev/null || true
	git -C "$dir" remote add origin "$repository"
	(cd "$dir" && git_auth fetch -q --depth 1 origin "$commit")
	git -C "$dir" checkout -q --force FETCH_HEAD
	git -C "$dir" clean -qfd -e vendor -e node_modules -e .env
	echo "graft: $dir is $repository at ${commit:0:12}"
}

update() {
	local repository branch ref commit
	repository=$(value repository)
	branch=$(value branch)
	ref=${1:-${branch:-main}}
	commit=$(resolve "$repository" "$ref")
	if [ "$commit" = "$(value commit)" ]; then
		echo "graft: already at ${commit:0:12}"
	else
		sed -i.bak "s/^commit[[:space:]]*=.*/commit     = \"$commit\"/" "$lock" && rm -f "$lock.bak"
		echo "graft: locked $repository at ${commit:0:12}"
	fi
	[ -L "$dir" ] || fetch
}

use() {
	local path=${1:?usage: ./graft.sh use <path to the Laravel PHP app>}
	[ -f "$path/artisan" ] || { echo "graft: $path isn't a Laravel app" >&2; exit 1; }
	rm -rf "$dir"
	ln -s "$(cd "$path" && pwd)" "$dir"
	echo "graft: serving $(readlink "$dir"); ./graft.sh fetch goes back to the locked commit after you delete the link"
}

status() {
	echo "lock:     $(value repository) $(value branch) $(value commit)"
	if [ -L "$dir" ]; then
		echo "$dir: $(readlink "$dir") (working copy)"
	elif [ -d "$dir/.git" ]; then
		echo "$dir: $(git -C "$dir" rev-parse HEAD)"
	else
		echo "$dir: not fetched (./graft.sh fetch)"
	fi
}

case ${1:-} in
fetch | status) "$1" ;;
update | use) "$1" "${@:2}" ;;
*) sed -n '2,12p' "$0" | sed 's/^# \{0,1\}//'; exit 2 ;;
esac
