**RAGE** — **R**esilient **A**rchive for **G**uaranteed **E**xistence

a filesystem born from rage, engineered to never betray you.

## why

windows rolled back an entire C: drive because `hiberfil.sys` failed to load.
5MB of work, gone. no warning, no recovery, no mercy.

RAGE is the opposite: **every write keeps history, nothing is ever lost.**

## manifest

- no hiberfil.sys. we don't hibernate, we **remember**
- every save = automatic version snapshot
- `rage restore <file>` restores ONE file, not your entire OS
- corrupt file? previous version is 1 command away
- the FS literally cannot do what windows did to you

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

## origin story

built after windows destroyed 5MB of Haydee map work on 2026-12-13 via a
hibernation file bug that has existed since XP and was never fixed.

the name says it all: **guaranteed existence** — nothing stored in RAGE can be deleted by a crashed OS, a bad update, or a hibernation file having a tantrum.
