#!/usr/bin/env bash
# ci-lint.sh <full sha>: wait for the lint job of a commit and print its errors.
set -u; cd "$(dirname "$0")/../.."
sha=${1:?full commit hash}
until r=$(gh run list --commit $sha --json databaseId -q '.[0].databaseId') && [ -n "$r" ]; do sleep 10; done
until [ "$(gh run view $r --json jobs -q '.jobs[]|select(.name=="lint")|.status')" = completed ]; do sleep 20; done
j=$(gh run view $r --json jobs -q '.jobs[]|select(.name=="lint")|"\(.databaseId) \(.conclusion)"'); echo "$j"
gh api --allow-escape-sequences repos/michelabboud/paperclip-rs/actions/jobs/${j% *}/logs | cut -c30- | sed 's/\x1b\[[0-9;]*m//g' | sed '/Post job cleanup/,$d' | grep -A16 '^error' | head -200
