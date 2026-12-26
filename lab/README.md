# Play the shipped program with the real Claude Code

1. Write the full commit ids of the 2 programs into `lab/binaries` (`main` is the one to compare with, `new` the one to check) and the number of rounds into `lab/rounds`, then commit.
2. Push that commit with `git push origin HEAD:refs/heads/climb/claude-shipped-run-<name>`: GitHub builds both release binaries, prints their sha256 and plays 16 situations with `pidfd_open` allowed, refused with ENOSYS and refused with EPERM, in about 15 minutes for 20 rounds.
3. Read the log of the 3 `play` jobs, where each situation ends in `SAME, clean`, except `4d`, which is `SAME, NOT CLEAN` because a SIGKILL of cielR leaves what the shell started on main too, and delete the branch afterwards.
