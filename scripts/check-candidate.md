# Check a Cargo release candidate

Run `scripts/check-candidate.py <commit-or-tree>` in the repository to check.
Use Python 3.11+, Git and the project's installed Rust toolchain with a populated
offline Cargo cache. Set `TMPDIR` to private scratch outside the checkout on
build workers. Run the isolated fixtures with `python3 scripts/test_check_candidate.py`.

The command reads Git blobs into a temporary directory. It leaves the checkout,
index, refs, Git configuration and original lock untouched. The root workspace
must be self-contained. External links and submodules are unsupported.
Cargo resolves manifests with `--offline --locked`. The host filter limits
the source archives required in the cache. The lock graph includes other
targets. A missing cache entry fails the check. This checks dependency
consistency only. Run the affected build and tests separately.

For a shared main branch, include all related manifests, sources and the lock
in the same path list. In Bash, set `paths` to the reviewed paths and check
the exact commit before publishing.

```bash
set -e
test "${#paths[@]}" -gt 0
git add -- "${paths[@]}"
git commit --only -m "$message" -- "${paths[@]}"
candidate=$(git rev-parse HEAD)
git show --stat "$candidate"
scripts/check-candidate.py "$candidate"
```

After reviewing the displayed commit, publish that exact SHA with
`git push origin "$candidate:refs/heads/main"`. If main advanced, check
the new candidate before pushing. For a downstream
merge, record both README blob IDs first. Merge the verified upstream SHA into
downstream main, check the merge SHA with the same command and push it. Compare
both remote tips with `git ls-remote origin refs/heads/main` in each repository.
In the downstream repository, verify `git merge-base --is-ancestor "$candidate" "$merge"`
and `git diff --exit-code "$candidate" "$merge" -- "${paths[@]}"` for shared
paths. Verify each README against its own recorded ID.
