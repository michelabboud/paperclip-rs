#!/bin/bash
# ci-fails.sh <full sha>: wait for the run, print failed tests and compile errors per job
cd "$(dirname "$0")/../.."
for i in $(seq 20); do R=$(gh run list --commit "${1:?full commit hash}" --limit 1 --json databaseId -q '.[0].databaseId'); [ -n "$R" ] && break; sleep 10; done
[ -z "$R" ] && { echo "no run found"; exit 1; }
gh run watch $R --interval 60 >/dev/null 2>&1
gh run view $R --json status,jobs -q '.status, (.jobs[]|"\(.databaseId) \(.name) \(.conclusion)")' | while read id n c; do
 echo "JOB $id $n $c"; [ "$c" = failure ] || continue
 gh api --allow-escape-sequences repos/michelabboud/paperclip-rs/actions/jobs/$id/logs | cut -c30- | sed 's/\x1b\[[0-9;]*m//g' | grep -E '^test .*\.\.\. FAILED|^error(\[|:)' | sort -u
done
