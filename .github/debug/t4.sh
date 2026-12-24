git config --global user.name T; git config --global user.email t@example.test
rm -rf /w /s; mkdir /w; cd /w; git init -q -b main far; (cd far; printf one>file; git add file; git commit -qm one); git clone -q far near; cd near; mkdir in out; for f in in/file out/file out/other; do printf one>$f; done; git add .; git commit -qm folders
mkdir -p .paperclip/worktrees; G="git -c core.hooksPath=/dev/null -c core.fsmonitor=false -c protocol.ext.allow=never -c submodule.recurse=false -c maintenance.auto=false"
$G worktree add --no-track -b one --end-of-options /w/near/.paperclip/worktrees/one $(git rev-parse main) 2>/dev/null; cd .paperclip/worktrees/one; git sparse-checkout set --cone in; ls; mkdir out; printf changed>out/file
N=/w/near/.git/worktrees/one; cat $N/gitdir; mkdir /s; cp $N/index /s/staged
GIT_INDEX_FILE=/s/staged $G ls-files -t -z | tr '\0' ' '; echo
I=$(GIT_INDEX_FILE=/s/staged $G write-tree)
export GIT_INDEX_FILE=/s/files
$G read-tree $I; $G ls-files -t | tr '\n' ' '; $G add --ignore-removal --sparse -- .; echo; $G ls-files -t | tr '\n' ' '; echo "deleted: $($G ls-files --deleted|tr '\n' ' ')"; T=$($G write-tree); git ls-tree -r --name-only $T| tr '\n' ' '; echo
strace -V >/dev/null 2>&1
