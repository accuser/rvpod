#!/usr/bin/env bash
# Is the commit being deployed still the tip of main? Writes `current=true` or
# `current=false` to $GITHUB_OUTPUT, and says so in the job summary when it is
# not, so that a run that has been overtaken skips its remaining steps visibly
# instead of failing, and never switches production back to an older commit.
#
#   GH_TOKEN=… SHA=<commit> WHEN="before uploading" bash deploy/is-tip.sh

set -euo pipefail

tip=$(gh api "repos/$GITHUB_REPOSITORY/commits/main" --jq .sha)
if [ "$tip" = "$SHA" ]; then
    echo "current=true" >> "$GITHUB_OUTPUT"
    echo "$SHA is still the tip of main ($WHEN)"
else
    echo "current=false" >> "$GITHUB_OUTPUT"
    echo "main has moved to $tip, so $SHA is not published ($WHEN); the newer commit's run will deploy it"
    {
        echo "### Not published"
        echo "main moved from \`$SHA\` to \`$tip\` $WHEN, so this run stopped without changing production."
    } >> "$GITHUB_STEP_SUMMARY"
fi
