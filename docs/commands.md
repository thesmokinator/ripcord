# Commands

```sh
ripcord list                                        # plans and destinations
ripcord run --plan <name>                           # one plan
ripcord run --all                                   # every plan, in sequence
ripcord run --plan <name> --resume                  # continue an interrupted run
ripcord run --plan <name> --dry-run                 # preview (still downloads/exports locally)
ripcord status                                      # last run per plan
ripcord snapshots --plan <name>                     # runs/snapshots of a plan
ripcord verify --plan <name>                        # manifest vs destination (existence)
ripcord verify --plan <name> --deep                 # also download+decrypt+hash every object vs manifest SHA-256
ripcord restore --plan <name> --out <dir>           # restore one plan
ripcord restore --all --out <dir>                   # restore every plan into one tree
ripcord restore --plan <name> --run <id> --out <dir>
ripcord restore --plan <name> --out <dir> --check    # hash each restored file vs manifest SHA-256
ripcord prune --plan <name> --keep-last 7 --keep-daily 14          # dry run
ripcord prune --plan <name> --keep-last 7 --keep-daily 14 --yes    # apply
```

Global flags: `--config <path>`, `--json` (machine-readable stdout; progress stays on stderr), `--quiet`.

Exit codes: `0` success, `1` fatal error, `2` run completed with per-item errors (details in the manifest and the final report).

See [README: Restore](../README.md#restore) for the quick restore workflow.
