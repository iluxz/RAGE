<p align="center">
  <img src="rageicobetter.png" alt="RAGE" width="400">
</p>

# RAGE

**R**esilient **A**rchive for **G**uaranteed **E**xistence

a filesystem born from rage, engineered to never betray you.

## why

windows rolled back my entire C: drive because `hiberfil.sys` failed to load.
half of the good things i did yesterday were gone

RAGE is the opposite: **every write keeps history, nothing is ever lost.**

## manifest
- every save = automatic version snapshot
- `rage restore <file>` restores ONE file, not your entire OS
- corrupt file? previous version is 1 command away
- the filesystem literally cannot do what windows did to you

## phases

| phase | what | status |
|-------|------|--------|
| 1 | `rage` CLI — auto-version a directory, restore, diff, history | **current** |
| 2 | FUSE filesystem (linux) | planned |
| 3 | WinFsp filesystem (windows) | planned |
| 4 | kernel FS module + on-disk format | planned |

phase 1 alone would have saved the map.

## usage (phase 1)

```
rage init                  # start versioning current directory
rage watch                 # auto-snapshot on change
rage history <file>        # list all versions
rage restore <file> [n]    # restore version n (default: previous)
rage diff <file> [n]       # diff against version n
rage status                # what's changed
rage log                   # list all snapshots
rage verify                # prove every snapshot hash is intact
```

## license

GPL-3.0 (born to be free, like LiberNT)
## things worth knowing

- RAGE is not meant to copy or inspire from Rockstar's RAGE engine. The acronym and what it actually is, is fully different. Only the name is the same.
- RAGE is partitally coded by AI.
- RAGE will and always will be open source.
- Forking is allowed.
