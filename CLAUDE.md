# Funkuino — ESPuino management

Tooling to manage an [ESPuino](https://espuino.de) (an ESP32-based, RFID-controlled
audio player for kids) over the network, so the media library and settings can be
driven from scripts instead of clicking through the web interface.

The primary users are German-speaking (the Studio UI and the embedded agent
talk German); **code and documentation stay in English.**

Single-maintainer repo: **commit straight to `main`**, no feature branches. Keep
the history clean — while iterating on feedback about a change, **amend** its
commit instead of stacking "fix the fix" commits on top.

## The device

- Reachable at `espuino.local` by default; any hostname/IP works via `--host`
  or `ESPUINO_HOST`.
- Firmware: ESPuino `dev` branch — a prebuilt GitHub build (reports e.g.
  `20260720-DEV`), installed via OTA through the device's own web interface, not
  compiled locally. FTP credentials default to `esp32` / `esp32`.
- The audio library lives on the attached storage. The same files are kept
  locally in `files/` (git-ignored — large & private); the mirror pushes `files/`
  to the device.
- Firmware source: [biologist79/ESPuino](https://github.com/biologist79/ESPuino)
  (`dev` branch). A local checkout is the reference for API/behaviour questions
  and the workbench for custom-firmware branches (see Roadmap; first shipped
  fix: upstream PR #444). PlatformIO builds need a venv with a PlatformIO
  version that resolves the pioarduino platform (6.2.0a3 works, stock 6.1.19
  does not).

## Layout

One Rust program, `funkuino <command>`, with the web page built in. (It was
Python until 0.5.0; the files it reads and writes are the same.)

```
Funkuino/
  Cargo.toml            # the crate; owns the version of everything we ship
  src/
    cli.rs              # command dispatcher; extensions
    paths.rs            # code/data/config folders, config.json, credentials.env
    state_file.rs       # durable JSON manifests (fsync, .bak, .corrupt-…)
    run_lock.rs         # one sync per box, one print run at a time, across processes
    files.rs            # naming conventions, walking, NFC, remote paths
    device.rs           # HTTP API client + device quirks (the knowledge lives here)
    sync.rs             # `sync`: the rsync-style mirror
    sync_state.rs       # per-device upload manifest
    rfid_cards.rs       # RFID card table shared by all devices + reconcile logic
    ytdlp.rs            # runs yt-dlp
    ffmpeg.rs           # runs ffmpeg; the up-front check and install hint
    download.rs         # `download`: yt-dlp in the ESPuino naming conventions
    prepare.rs          # `prepare`: concat + spoken intro (Hörspiel merge)
    covers.rs           # `covers`: extract embedded covers -> card-covers/
    cards.rs            # `cards`: select due covers, hand them to a backend, mark them
    render.rs           # crop covers, lay out sheets, write the PDF
    backends/           # print media: pdf, kartenschmiede, plugin (external programs)
    print_state.rs      # manifest of already-printed covers
    library.rs          # library scan -> per-card pipeline status
    studio/             # `studio`: api (routes), page (what the browser loads),
                        #   hub (events), devices (box connections), jobs, settings, media
    agent/              # the embedded agent: claude (CLI protocol), session, policy
                        #   (permissions, prompts), shell (reads command lines)
  web/                  # Studio's vanilla-JS frontend (index.html, app.js, style.css)
  tests/                # integration tests against simulated boxes and a fake claude
  dev/                  # crate `funkuino-dev`, never shipped: simulated ESPuino,
                        #   demo library, headless screenshots, app icon
  bin/funkuino          # checkout only: build if needed, then run
  sync download …       # checkout only: one-line wrappers, `./sync` == `funkuino sync`
  mac/                  # Funkuino.app (see macOS app)
  pyproject.toml        # the wheel around the binary (see The wheel)
  extensions/           # git-ignored; commands not shipped with the app (see below)
  files/                # local media library (git-ignored) -> mirrored to device
  card-covers/          # git-ignored; full-res title images for printing cards
  print-sheets/         # git-ignored; generated printable PDFs
  status/               # git-ignored; sync-<mac>.json, print-history.json, rfid-cards.json, README.txt
```

External tools: **yt-dlp** (downloads), **ffmpeg** (conversion, merge) and macOS
**`say`** (spoken intros). They stay separate programs. yt-dlp in particular must
be updatable without a new Funkuino, because sites change. The packaged app
brings its own yt-dlp and ffmpeg; a pipx install brings yt-dlp. `ytdlp.rs` looks
next to our own binary first, then on PATH, and always passes `--ignore-config`:
a user's own output template would break the naming.

**ffmpeg is checked up front, never discovered by a crash.** Everything audio
needs it. `ffmpeg::require(purpose)` fails with an install command at the start
of `prepare`/`download`/`covers`: before a long download, not after.
`install_hint()` reads /etc/os-release so the Linux hint names the right package
manager. `ffmpeg::status()` additionally looks for **libmp3lame** (a build
without it counts as installed and then fails every conversion) and feeds
Studio's `/api/state` → `tools.ffmpeg` → a persistent banner. `say` is treated
differently on purpose: missing it only drops the spoken intro.

### Commands: one dispatcher

`funkuino <command> [args…]` is the single entry point: the commands in
`cli.rs`, then whatever `<data folder>/extensions/` adds (see *Extensions*). In
a checkout `bin/funkuino` builds the release binary if anything changed and runs
it; the `./sync`, `./download`, … wrappers are one-liners onto it for humans.

**The Studio agent must use the `funkuino <command>` form** (its sessions get the
binary's folder on `PATH`). The reason is the permission layer: the allow and ask
rules in `agent/policy.rs` are *text* patterns matched against the Bash command
line, and the `./` form only matches while the agent's cwd is the checkout. A
path handed over in an environment variable would be worse still:
`$FUNKUINO_HOME/sync`, `"${FUNKUINO_HOME}/sync"` and the expanded absolute path
are three different strings, so an ask rule would be one spelling away from
silently not firing. Both spellings are listed in the ask rules, and
`shell::head()` keeps the *subcommand* for the dispatcher (`funkuino sync`), so
an "always allow" on a harmless subcommand cannot generalise to `funkuino sync`.

Print with the `out!`/`err!` macros, not `println!`, which panics when the reader
goes away (`funkuino … | head`).

### Code, data and config folders

All in `paths.rs`. The program is self-contained: the web page and this file are
compiled in. Only a binary running from a checkout (`paths::checkout()`) reads
`web/` from disk, so a frontend edit needs a reload and no build.

`paths::data_root()` is where the **user's stuff** lives and is what everything
else derives from: `files/`, `card-covers/`, `print-sheets/`, `status/`,
`extensions/`, `CLAUDE.local.md`, and the agent session's cwd. **Nothing in it
is hidden**: someone copying a library by hand takes the folders they can see,
and a lost `status/` means re-uploading everything and reprinting every card
(it says so in its own README.txt). Its manifests stay separate files: the sync
manifest is rewritten twice per uploaded file, and that write must not be able
to take the print history with it.

It resolves as **`FUNKUINO_DATA_DIR` > `data_dir` in `config.json` > the checkout
> `~/Funkuino`**. `config.json` is in `FUNKUINO_CONFIG_DIR` or the platform's
config folder: `~/Library/Application Support/Funkuino`, `%APPDATA%\Funkuino`,
else `$XDG_CONFIG_HOME/funkuino`. Both are also options, given before the
command: `funkuino --config-dir DIR --data-dir DIR <command>`. `--config-dir` is
how the app's first-run flow is tested without disturbing the real installation.
The config file is how the packaged app tells the command line which folder it
was pointed at, so both operate on one library.

**Credentials do not live in the library**: `credentials.env` (`SDK_TOKEN=…`)
sits next to `config.json`, because a media library gets copied, shared and
backed up. `.env` in the data folder or the checkout is still read, for older
setups; that is decided per key, so a cleared secret stays as `KEY=` lest the old
file show through. The agent's transient progress files live there too, and
`locks/` (`run_lock.rs`): not in the library, which may be on a network drive.

**Durability** (`state_file.rs`): temp file + rename is only half of it. The
rename can reach disk before the data, and a power cut then leaves an *empty*
manifest. So the temp file is fsynced before the rename and the directory after
it. Each run keeps one previous-good `.bak`, and a file that does not parse is
kept as `.corrupt-<ts>` rather than ignored: starting fresh would overwrite the
evidence, and a corrupted manifest would look like a new installation while
quietly re-uploading the whole library. Callers report the outcome
(`LoadStatus::warning`). **Reading never changes the disk**; the save that
replaces a damaged file puts it aside. Studio reads the manifests for display
long before a run does, and when reading moved the file away, that first look
used up both backup and warning. SQLite was considered and rejected: it drops
`-wal`/`-shm` siblings next to the file (the very thing a hand-copied library
loses), makes the state unreadable to the user, and would still need the
pending-marker semantics modelled by hand.

### Extensions

Commands that are not shipped live in `<data folder>/extensions/`:

```
extensions/topic.py                  # the command: `funkuino topic …`
extensions/topic.permissions.json    # {"allow": [...], "ask": [...]} for the agent
```

Any executable will do; a `.py` file is run with the system's `python3`. It gets
`FUNKUINO_DATA_DIR` and `FUNKUINO_CONFIG_DIR` in its environment and `funkuino`
on its `PATH`, and does its work by calling `funkuino …`. There are no modules
to import (before the Rust version there were: `import espuino`, `download`, …).
`funkuino download --audiobook` takes several URLs and merges them in the given
order, which is what a script that picks tracks by itself needs.

`policy::rules()` merges every `*.permissions.json` into the allow and ask rules,
so an extension carries its own gating. One that declares nothing falls through
to the auto-mode classifier, which is the safe default. A broken file is skipped,
never fatal. `.agent-allow.json` in the data folder or checkout is read too.

A program in `extensions/card_backends/` adds a print medium (see *Print
backends*).

## Quickstart

```bash
# needs Rust (https://rustup.rs), ffmpeg and yt-dlp; the first run builds
./sync                 # upload new/changed files from files/ to the device
./sync --dry-run       # show what would change, touch nothing
./sync --delete        # also remove device files not present locally
./sync --host <ip>     # target a specific device
```

Checks before handing over a change:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test             # needs no box, network or ffmpeg; about 10 s
node --check web/app.js
```

`tests/common/mod.rs` sets up a throwaway installation with simulated boxes
(`funkuino_dev::fake`), and `tests/agent.rs` a stand-in for the Claude CLI. To try
things by hand: `cargo run -p funkuino-dev -- fake-espuino --port 8181 --name Anna`
is a box on localhost, `… seed <folder>` a demo library.

Config precedence: CLI flags > `ESPUINO_*` env vars > saved settings >
defaults. Relevant vars: `ESPUINO_HOST`, `ESPUINO_LOCAL_DIR`,
`ESPUINO_REMOTE_ROOT`, and `ESPUINO_HTTP_USER` / `ESPUINO_HTTP_PASSWORD` (only
if the web UI is password protected). The saved settings are `host`,
`remote_root` and `http_user` in `config.json` and `ESPUINO_HTTP_PASSWORD` in
`credentials.env` — what Studio's settings dialog writes, read by
`device::Config::load`, so every command talks to the device set up there.
`FUNKUINO_DATA_DIR` moves the whole data folder:
`FUNKUINO_DATA_DIR=/Volumes/Media/Funkuino ./cards --dry-run`.

## How the mirror works (and why)

One-way mirror `files/ -> device`, rsync-style:

1. **Existence** comes from a fast recursive HTTP directory listing. A file the
   manifest calls synced but the box no longer has (new or formatted SD card) is
   uploaded again. Names are compared as FAT does (`sync::fat_name`: no case, no
   trailing dots or spaces), or such files would be sent at every sync.
2. **Change detection** comes from a local per-device manifest
   (`status/sync-<mac>.json`) recording the size+mtime of each file we last
   uploaded — the device offers no cheap way to read a remote file's size.
3. New and changed files are uploaded (strictly one at a time). `--delete`
   removes device files/dirs absent locally (with a guard: it refuses if the
   local side is empty; `/backup.txt` is never deleted).
4. One run per box at a time, whoever starts it (`sync::claim_box`): terminal,
   Studio and the agent would otherwise share the SD card and the manifest.

**Crash / Ctrl+C safety (important).** A file is only ever trusted as synced
after its upload *confirmably* completed:

* Before an upload starts we write a `pending` marker for that path and save the
  manifest immediately; after success we overwrite it with size+mtime and save
  again. So the manifest is written incrementally, not once at the end.
* A `pending` entry left by an interrupted run means "we started this and never
  confirmed it" → it is re-uploaded next run, never skipped. This is why an
  aborted upload cannot leave a silently-truncated file that later looks done.
* `adopt` (trusting a file that is on the device but not in our manifest, e.g. a
  pre-populated library) is **off by default** — we cannot verify such a file is
  not a truncated leftover, so we re-upload it. Pass `--adopt-existing` only for
  the deliberate one-time seeding of a device already known to hold good files.
* **Studio asks instead of guessing** (a box whose SD card was filled at a
  computer). `sync::mirror()` counts the device files the manifest has no entry for
  (`Stats::adoptable`); with `offer_adopt` a real run returns right after the
  listing, before the first upload, with `adopt_offered` set, and Studio's Sync
  tab shows "N von M Dateien liegen dort bereits …" with *Übernehmen und
  synchronisieren* (`POST /api/sync {"adopt": true}` = `--adopt-existing`),
  *Alle neu hochladen* (`adopt: false`) and *Abbrechen*. A dry run runs to the
  end and asks the same afterwards. It asks whenever such files exist, not
  only for an empty manifest: a unit uploaded from the Bibliothek first would
  otherwise have made the question never come. It does **not** ask when the
  manifest was recovered from its `.bak` or lost
  (`SyncState::knows_own_uploads`): only a cleanly loaded manifest guarantees
  that a file it lacks is not one of our own interrupted uploads, since those
  always leave a pending marker. That doubt is kept in the manifest
  (`uncertain`) until a sync has run to the end. The answer carries which box and
  base folder the question was about (`offer`), since another tab may have
  switched boxes meanwhile. The CLI's dry run points at
  `--adopt-existing` in the same situation.

**Large files.** The device writes to SD slower than the network delivers, so a
big POST body fills the TCP window and the send blocks; a fixed short timeout
would abort it part-way (leaving a truncated file). The upload timeout is
therefore scaled to the file size (≥40 KiB/s floor) — needed for the ~30–40 MB
Hörspiel files. Observed throughput is ~700–800 KiB/s.

**Device identity:** each sync first calls `/info` and keys the manifest by the
device's **MAC address** (`status/sync-<mac>.json`), not the host name. So the
same physical device reached as `espuino.local` or by IP shares one manifest,
and two different ESPuinos get independent manifests automatically — just run
`./sync --host A` and `./sync --host B` (give the second device a distinct
hostname). The host name is stored only as a label.

## Downloading & preparing audio

`./download <url>` fetches audio into `files/` in the library's conventions
(128 kbps MP3, embedded cover + title/artist tags, umlauts/spaces kept). It
auto-detects the kind; override any name part with flags.

| Kind | Trigger | Result |
|------|---------|--------|
| Single song | single video | `Lieder/<Artist> - <Title>.mp3` |
| Music album | playlist | `<Artist> - <Album>/<NN> <Title>.mp3` (index as wide as the track count needs → keeps album order) |
| Hörspiel | playlist + `--audiobook` | `<Series>/<NNN> - <Title>.mp3` — all parts merged into ONE file with a spoken "<Series>. <Title>." intro (Folge index always 3 digits) |

Names come from source metadata. For an **album** the flat playlist is useless
(no artist; it titles itself `Album - <name>`), so `download` probes the first
track's tags for the real `artist`/`album` and strips any `Album -/EP -/Single -`
prefix — a plain `./download <album-url>` now yields a sane `<Artist> - <Album>/`
without a first failed attempt. Still pass `--artist`/`--album` when you want a
specific attribution: the track tag credits the *performer* (e.g. Der
Traumzauberbaum tags as `Helmut Müller-Lankow`), not always the composer/name a
human expects (`Reinhard Lakomy`). For a Hörspiel you must pass `--series`,
`--number`, `--title` (source titles are unreliable) — and often `--intro`,
because the folder name may not be speakable (e.g. folder `Die drei ??? Kids`
but intro `"Die drei Fragezeichen Kids. Panik im Paradies."`). yt-dlp cannot tell
a Hörspiel from a music album, so `--audiobook` is explicit — the assistant
picks it per URL. `--sync` mirrors to the device afterwards.

`./download --probe <url>` downloads nothing and prints one JSON object with
what classifying and naming needs: playlist title and count, every entry with
its duration, the first track's tags (artist, album, release year, channel),
and the names a plain song/album download would pick. The intake agent starts
with it instead of hand-rolled `yt-dlp -J` pipelines (which took it three
rounds). Probing passes `--ignore-no-formats-error`, so Premium-only tracks still
yield their tags without cookies. Every download reports its card cover:
`cover -> <path>`, or a `WARNING` with the reason (no thumbnail, or ffmpeg
could not convert it) — a silent miss used to send the agent digging through
the code.

**Matching the existing library.** `download` compares nothing: it creates
the folder exactly as the series/artist name is passed, so `--series "Bibi &
Tina"` next to an existing `files/Bibi und Tina/` yields a second folder (and a
second group in Studio). So before every download, look in `files/` for what the
new title belongs to and take over its spelling verbatim:

- **Hörspiel**: a folder for the series (also with `Folge N` subfolders) → use
  its exact name as `--series`, and pick `--number` to fit the existing Folgen
  (the episode's real number if the source names one, not simply max + 1).
- **Album / song**: an `<Artist> - …` folder or `Lieder/<Artist> - …` track by
  the same artist → pass that exact spelling as `--artist`, even if the source
  tags it differently.
- Compare loosely (case, `&`/`und`, umlauts vs. ae/oe/ue, `???` vs.
  `Fragezeichen`, a missing `Die`), but ask the user instead of guessing when the
  match is ambiguous, the number collides with an existing file, or the existing
  spelling looks wrong itself. Never rename existing folders on your own: that
  re-uploads them and orphans their RFID card assignments.
- **A `_` in a folder name is a character file names cannot hold.**
  `download` turns `/\:*?"<>|` into `_`, so the series *Die drei ???
  Kids* lives in `files/Die drei ___ Kids/`. Always pass the real spelling
  (`--series "Die drei ??? Kids"`): the folder comes out the same, and the
  name also goes into the artist/album tags, which keep the `???`. Never
  pass the `_` folder name as `--series`/`--artist`: the tags would then
  read `Die drei ___ Kids`.

Every download prints its target before it starts: `Folder: <path>/ -> new
folder` or `-> existing folder, N file(s) (Folgen 001-003)`, plus a `NOTE:`
when the given name was respelled for the folder. So the agent need not list
the folder or read the code to check where a download lands.

**Parallel downloads** (several Studio sessions at once) do not touch each
other's files. A song and a Hörspiel download into a work dir of their own,
`<target folder>/.__dl_<key>_<pid>__/` (`files::is_ignored`, so sync
and Studio skip it), and only the finished MP3 is moved into place; a work dir
whose process is gone is removed by the next run. Neither overwrites: a
Hörspiel stops before downloading when its Folge number is taken
(`NNN - *.mp3` exists, whatever the title) or another run is downloading the
same number right now, a song when `Lieder/<Artist> - <Title>.mp3` exists —
each with an `ERROR:` naming the file. The number then is the user's call.
`prepare` refuses likewise when its output exists. Finished files are put in place
with `files::move_new`, which cannot replace one that appeared in between.
Albums still download straight into their folder; two runs of the *same*
album would collide, different albums do not.

**A Hörspiel from several links**: `--audiobook` takes any number of URLs
(videos or playlists) and merges all their tracks in the given order.

```bash
./download "<song-url>"
./download "<album-url>" --artist "Rolf Zuckowski" --album "Meine Lieder"
./download "<url>" --audiobook --series "Bibi und Tina" --number 1 --title "Das Fohlen"
```

### Multi-story Hörspiel-Folge (one folder, one card, stories navigable)

Some releases are a single *Folge* bundling several self-contained stories, each
split into `… - Teil 1/2/…` parts (e.g. *Kleiner Dodo - Folge 1* = 17 tracks = 7
stories). yt-dlp sees a plain music album; a plain `./download` lands them as 17
separate part-tracks. What we actually want (decided with the user):

- **One file per _story_** — not per part, not one giant merged Folge: group the
  tracks by the text before ` - ` and merge each story's parts with
  `ffmpeg -f concat -c copy` (no re-encode), named `NN <Story>.mp3` in the
  original appearance order.
- **Folder layout `files/<Series>/<Folge N>/`** — the *Folge* folder is the card:
  it plays as one playlist and the ESPuino's prev/next buttons step between the
  stories. So `files/Kleiner Dodo/Folge 1/01 Der seltsame Kasten.mp3`, ….
- **One cover for the whole folder** at `card-covers/<Series>/<Folge N>.jpg`
  (mirrors the folder = one card), *not* one per story. The album download already
  saves a single folder cover — just move it to the mirrored path.
- **No spoken intro, no embedded cover** (device has no display; stories are
  self-contained), and **drop any marketing parenthetical** from names, e.g.
  `(Das Original-Hörspiel zur TV-Serie)`.

There is no `./download` flag for this shape yet: download as an album, then
regroup and merge per story with shell and ffmpeg (write the concat list with
absolute paths, one `file '<path>'` per line, a `'` in a path as `'\''`), into
`<Series>/<Folge N>/`.

`./prepare <folder>` runs the Hörspiel merge standalone on any folder of tracks:
render a spoken intro with macOS `say` (system default voice — do **not** pass a
named voice, they sound bad), and concat everything with `ffmpeg -c copy` (no
re-encode; the intro is rendered to the tracks' exact sample-rate/channels so
streams join cleanly). `prepare::spoken_title()` turns separators into sentence breaks so
`say` pauses (`"A - B"` → `"A. B."`).

**Cover art.** The device has **no display**, and a large cover at the very start
of a file makes the first seconds stutter (the decoder reads the whole ID3 tag
before audio). So audio is **not** given an embedded cover by default (`--embed-cover`
opts back in). Instead the full-resolution title image is written to
`card-covers/<same path>.jpg` — for printing RFID cards. `./covers` (re)extracts
these from any already-embedded covers in `files/` (e.g. the existing library);
new downloads save theirs automatically. Sync ignores image files, so covers
never reach the device.

One card == one RFID tag == one title image, so the granularity follows what a
card plays: a Hörspiel is one merged file → one cover; a **song** is one file →
one cover; an **album** is the whole *folder* played as one playlist → a **single**
cover at `card-covers/<Artist> - <Album>.jpg` (`download` saves just one, not
one-per-track). Note `./covers`, which walks `files/` per-mp3, would
re-create per-track covers for an album — so re-extract albums with care.

## Printing RFID cards

`./cards` lays the `card-covers/` images out into printable A4 **PDF sheets**
(`print-sheets/cards-<timestamp>.pdf`). The physical workflow: print a sheet,
stick a round RFID tag on the back of each image, laminate the whole page, then
cut it into square cards.

- Cards are **6×6 cm** squares, **packed edge-to-edge** (3 per row → 3×4 = 12 per
  page by default), so each internal cut is shared between two cards. Thin grey
  **tick marks** in the page margins mark every cut line (top/bottom and
  left/right) so a ruler can be laid edge-to-edge for one straight cut per line.
- Source covers are typically 16:9 video thumbnails: a square title image (with
  the episode title baked in) centred between solid colour bars. `render.rs`
  **trims the uniform bars and centre-crops to a square** (`square_card`),
  reproducing the manual crop. The
  title text is inside the square, so it survives; the bars are only left/right.
- **Manifest (`status/print-history.json`, `print_state.rs`).** Printing is
  device-independent (a card maps to a *file*), so there is a single manifest
  next to the sync ones — not one per device like sync. It records size+mtime per printed
  cover. This is what makes **`./cards` with no arguments print only what's new**:
  a cover counts as new if it is absent from the manifest or changed. A real run
  marks the covers it placed as printed; the next plain `./cards` picks up only
  newly-added ones.

```bash
./cards                     # NEW covers -> a fresh PDF, then mark them printed
./cards --dry-run           # list what's new; write & mark nothing
./cards "Bibi und Tina"     # only this subpath (still new-only unless --all)
./cards --all               # include already-printed covers too
./cards --no-mark           # make a PDF but leave the manifest untouched
./cards --undo              # revert the last run: its covers are "new" again
./cards --reset ["subpath"] # forget print history -> those covers are "new" again
```

**Interactive picking lives in Studio.** Hand-picking covers onto a sheet (with
thumbnails, newest first, printed ones greyed/badged, backlog shortcut, undo
with hover-spotlight) is the **Kartendruck** tab of `./studio`. It goes through
the same backends and `cards::record_run`, so its sheets are identical to
`./cards`' and revert with the same `./cards --undo`.

**Full pages only.** You can only laminate whole A4 sheets, so a run whose last
page is partial (e.g. 10/12 cards) prints a `NOTE:` saying how many more covers
would fill it. The intended fix: **`./cards --undo`** drops that run (its covers
count as new again *and* its auto-generated sheet in `print-sheets/` is deleted —
a file named with `--out` is left in place, wherever it is), then download a couple more Hörspiele
and re-run `./cards` for a full sheet. Undo is stackable (repeat to step further
back); the manifest records each run's covers with their prior state so a run is
reverted exactly, and `--reset` prunes that history too.

Other flags: `--cols N`, `--card-cm F`, `--no-marks` (no cut ticks), `--no-trim`
(skip bar trimming), `--out FILE`. Pages render at 300 DPI. `--open` (default)
hands the result over (`backends::reveal`: `open` on macOS, the file's program on
Windows, `xdg-open` elsewhere).

### Print backends (`--backend`)

`cards` owns *which* covers are due and the marking; the medium is a
`backends::Backend`: its id, label and flags, `describe` (dry run), `emit` →
`Artifact`, optionally `preflight` and `notice`. A program in
`<data folder>/extensions/card_backends/` is a medium too, spoken to in JSON
(protocol in `backends/plugin.rs`); a shipped backend of the same name wins.
`cards::record_run()` is the **one** place a run is
written into `status/print-history.json`, for the CLI and Studio alike, so
`--undo`/`--reset` mean the same for every medium. It marks only the covers the
artifact lists as `placed` (all when None): a card the service refused stays
new, or it would never be ordered again. `pdf` is the default and the A4 path
above, unchanged.

**`kartenschmiede`** turns the due covers into a *draft* order at a card
service (a small shop with a card printer; the customer reviews and pays on the
order page, which `--open` opens). It uses only the credential-free customer
API — the order uuid is the credential — and records the order page as `url`
(plus `type: "pvc"`) on the run, so the print history is the only order record:
`--list` reads them back, `--forget UUID` strips the page from it. `--uuid U`
adds to an existing order and skips cards already in it. The cover goes up
exactly as it is on disk; the service fits it. The server defaults to the
reference deployment (`DEFAULT_SERVER`, run by the contributor of the backend —
accepted on purpose); `--server`, `KARTENSCHMIEDE_SERVER` or
`kartenschmiede_server` in `config.json` point it elsewhere. Not in
`credentials.env`: the address is no secret.

- **Third party, asked first.** A backend whose covers leave the machine
  provides `notice()` (title, text, link, in German like `LABEL`). Studio shows
  it as a dialog the first time the medium is chosen ("Okay, Dienst nutzen" /
  "Ablehnen"); only accepting stores the choice, together with the id in
  `print_consent` in `config.json`. The server refuses the medium in prefs,
  print and render requests until then (403 `needsConsent`), and a stored
  `print_type` without consent falls back to `pdf`. The CLI does not ask: typing
  `--backend kartenschmiede` is the choice. The dialog's link is opened by
  Studio (`/api/cards/notice-open`, only the backend's own address), because
  the macOS app's web view opens no new windows.
- **Undo cannot cancel an order.** `--undo` makes the covers new again and says
  that the draft stays at the service (re-ordering starts a second order).
  `--reset` keeps a run that carries an order page, with its covers pruned, so
  `--list` still knows the order; `undo_last` skips such runs.

## Funkuino Studio (`./studio`)

One localhost web app (default `http://127.0.0.1:8800`) covering the whole workflow, with an embedded Claude agent. Tabs:
**Bibliothek** (per-card pipeline view: Download · Cover · Sync · Druck · Karte —
the status boxes are also the actions: Sync-box uploads the unit, Druck-box
selects for printing via a floating print bar, Karte-box assigns/unassigns RFID
cards), **Agent**, **Sync** (mirror with live log; Dry-Run always previews
`--delete`; a pre-filled box gets the adopt question, see *How the mirror
works*), **Kartendruck** (the full card picker, integrated; sheets are
`./cards --undo`-compatible).

- **Settings dialog** (gear in the header, `GET`/`POST /api/settings`): device
  address, base folder on the device, HTTP login, the two optional features,
  port and "open browser at start". Saved in `config.json` (the HTTP password
  in `credentials.env`); a value equal to the default is removed from the file
  rather than written. The start options — `--host`, `--port`,
  `--browser/--no-browser`, `--cards/--no-cards`, `--agent/--no-agent` — and
  the `ESPUINO_*` variables are **overrides for one run only**: they win over
  the saved value, and the dialog names the flag/variable and the value in
  force under the field, while the field itself edits the saved value.
  Device settings and features apply live (the box connections are rebuilt and
  the library rescanned; refused with 409 while a sync runs); port and browser
  only at the next start. `--host` is also exported as `ESPUINO_HOST`, so the
  agent's `funkuino sync` targets the same device. The macOS app passes
  `--port` and `--no-browser` (the dialog hides those two in the app) but no
  longer `--host`, which would pin the device for the whole run; its setup
  screen merges into `config.json` instead of rewriting it.
- **Optional features can be switched off**: without Kartendruck the tab and
  the Druck column are hidden, without the agent its tab and the Bibliothek's
  URL field (URL downloads run through the agent). Their `/api/cards/*` and
  `/api/agent/*` endpoints then answer 404, and `/api/state` reports both under
  `features`. `page::render_index` marks the hidden elements in the served HTML,
  so they do not flash up before the first state arrives.
- **A unit = one RFID card**, derived from the `files/` naming conventions
  (album folder, Hörspiel file, `Folge N` subfolder, Lieder track). A top-level
  folder containing a **`.album` marker file** counts as an album too (used for
  compilations like `Kinderweihnacht` that lack the `Artist - Album` name form);
  the marker is ignored (`files::is_ignored`), so it never syncs to the device.
  Pipeline status comes from the existing manifests only — sync from the newest
  `status/sync-*.json`, print from `status/print-history.json`, covers from
  `card-covers/` — Studio adds no state files of its own.
- **Print medium**: a "Drucker" select in the Kartendruck toolbar lists the
  backend registry (`/api/state` → `cards.printTypes`); the choice is
  `print_type` in `config.json` and applies to the toolbar buttons, the picker
  and the Bibliothek's print bar alike. A medium without pages (`page: false`)
  drops the "N / 12 für die nächste Seite" counter and the auto-submit on the
  twelfth tile, and its buttons say "Bestellen". A Studio job only opens what
  it added to the print history: "nothing new" and Rückgängig add no run, so
  nothing pops up. The picker clears the log *before* its render request (the
  request returns only when the job is done), so an order's page and its
  failed cards stay readable.
- **Library sort**: a toolbar button switches between date (groups and rows
  newest-first, the default) and A–Z: series in German phone book order
  (`de-u-co-phonebk`, ä = ae), numbers natural (Folge 2 before Folge 10),
  `Folge` subfolders before single files within a series, the loose
  "Sonstiges" group last. The choice is stored as `library_sort` in
  `config.json` (`POST /api/prefs`, read back via `/api/state` → `prefs`), not
  in localStorage: that is keyed by origin *including the port*, and the macOS
  app starts Studio on a fresh port every launch.
- **Several devices** (one box per child, one library): config.json holds
  `devices: [{id, name, host}]` plus `active_device`; without the list there
  is one device from the old `host` key, and a single unnamed device is
  written back that way (`device::saved_devices` / `active_device`,
  `settings::devices_config`). `host` is kept equal to the active device's
  address for anything that reads only it. Base folder and login are shared.
  The header chip becomes a switcher (popover menu) once there are two;
  switching (`POST /api/device/select`) re-points Bibliothek, Sync and the
  player and is saved, so `funkuino sync` follows it (`--device NAME` picks
  another). Refused while a sync runs. Studio keeps a `DeviceConn` per
  device — client, lock, listener, now-playing — and connects to all at
  once, so cards reach a box whenever it is on; only the active box's
  `player` events reach the page. The Sync column reads the active device's
  manifest by MAC, before the MAC is known by the address stored in it.
  `--host`/`ESPUINO_HOST` pin a single device for the run, as before. An
  address may carry a port (`host:8080`, `device::split_host`), which is how
  several simulated boxes (`funkuino-dev fake-espuino`) run on one machine.
- **Cards are shared** (`rfid_cards.rs`, `status/rfid-cards.json`): Studio
  assigns into one table and reconciles every device against it at each
  connect: entries stored library-relative (`path`), verbatim
  (`fileOrUrl`, e.g. web radio) or as `modId`. Per device MAC it remembers
  the table it last saw, which tells "changed at the box" (wins, is learnt
  and sent to the other boxes) from "box is behind" (gets the shared value).
  A device seen the first time adds what the table lacks; on a conflict the
  table wins. A card missing on a box is pushed again, never read as a
  deletion (a wiped NVS must get its cards back, not wipe the other box);
  only an unassign in Studio deletes, via a tombstone a box that was off
  applies later. Only differing entries are POSTed: `POST /rfid` resets the
  card's saved play position. Assigning needs no box online (it is stored
  and sent later); the response, the toast, the Karte box (amber dot) and
  the switcher ("N Karten offen") name the boxes still waiting.
- **RFID assignment lives in the Bibliothek**: Studio keeps a passive, persistent
  websocket to each device (3 s `{"ping":{"ping":"ping"}}` keepalive, reconnect
  with backoff) — it hears every card placement (`{"rfidId": …}` broadcast),
  shows a sticky banner (naming the box when there are several), and a click
  on a row's Karte-box assigns the card into the shared table and on to every
  box via `POST /rfid` (playMode defaults per kind: song 1, Hörspiel 3,
  album/Folge 5; hover popover edits the mode). This listener also drives the
  online/offline display (connection drop ⇒ offline within ~15 s).
- **A title can have several cards** (duplicates, e.g. one printed card per
  child). The table is keyed by tag, so this needs nothing server-side; the
  UI decides: with a card on the reader that a unit does not have yet, a click
  on its Karte box *adds* it — onto an assigned unit too (it pulses then),
  taking over the playMode of the unit's first card. Only without a card on
  the reader, or with one of the unit's own cards on it, does the click open
  the unassign dialog, which marks the card lying on the reader. A card
  assigned elsewhere moves (a tag plays one thing). Each tag keeps its own
  saved play position on the box (`AudioPlayer_NvsRfidWriteWrapper` is keyed
  by tag), so two children's copies of a Hörspiel do not share a position.
- **Offline says why.** Listener and ping keep the last failure per box
  (`DeviceState::error`: the innermost OS error of the chain, DNS and timeouts
  by name). It goes to `/api/state`
  (`device.error`, `devices[].error`), the chip and switcher tooltips, a
  "Grund" row in the Sync tab and the ping toast, and to stderr once per new
  reason plus a "wieder erreichbar" line. It used to be a bare "offline":
  finding the case below took an afternoon.
- **`[Errno 65] No route to host` for every box = macOS's Local Network
  block**, not the boxes. Observed 2026-11-23: Studio started from an iTerm
  tab older than an iTerm update (its shell still hung off the previous
  version's `iTermServer-3.7.6` daemon) could reach no box, while `ping`,
  `curl` and Python from a newer tab could. A box that is off answers
  `EHOSTDOWN` ("Host is down") instead. Fix: start Studio from a new
  window/tab, or check System Settings → Privacy & Security → Local Network.
- **Download progress**: `download` writes a JSON status snapshot when
  `FUNKUINO_PROGRESS_FILE` is set (`progress.rs`); Studio sets it per agent session and streams the
  polled snapshots to the intake strip as a real per-track progress bar.
- **The agent is the user's own Claude Code CLI**, run as a child process and
  spoken to in its stream-json protocol (`agent/claude.rs`), as the Agent SDKs do.
  There is no SDK for Rust. It is authenticated with the subscription token in
  `credentials.env` (`SDK_TOKEN=…`, created with `claude setup-token`, valid ~1
  year — recreate it when sessions fail with auth errors). Sessions run in the
  data folder. A CLAUDE.md there is picked up by the CLI
  (`--setting-sources=project`); this one is compiled in and appended to the
  system prompt, unless the data folder is the checkout and the CLI finds it by
  itself. `CLAUDE.local.md` (data folder, else checkout) is appended too.
  Pasting a URL starts the guided intake flow (classify → download → verify
  naming/covers → report, questions in German).
- **Permissions** (deliberate design decision): `--permission-mode=auto` +
  guardrails (`agent/policy.rs`). Read-only tools, the harmless commands
  (`funkuino download` / `prepare` / `covers`) and `yt-dlp`, `ffmpeg` and simple
  file commands are allowlisted (deterministic,
  no classifier; a git-ignored `.agent-allow.json` may add machine-local
  patterns); an explicit **ask-list** (`funkuino sync`, `funkuino cards`,
  `sudo`, `git push` — via `--settings`
  JSON) always raises a browser permission card, because ask rules are
  evaluated *before* the mode; everything else is decided silently by the
  auto-mode classifier — it approves or **denies** (never asks; denials look
  like failed tool calls to the agent). `AskUserQuestion` is on the ask-list
  because auto mode otherwise skips the `can_use_tool` request, which the
  question cards depend on. Any sync from the agent deliberately needs approval (it would
  bypass Studio's device lock — even a dry-run does the full recursive device
  listing) and is auto-denied while a Studio sync runs.
- **`rm`/`rmdir` are gated by a PreToolUse hook** (`policy::gate`), not an ask
  rule: `Bash(rm*)` raised a card for every `rm -f /tmp/cover.webp` the agent
  tacked onto a command, so the user approved without reading. The hook parses
  the command line (`shell::rm_outside_temp`) and answers `"ask"` only when a target
  may lie outside the temp folders (`/tmp`, `/var/tmp`, `$TMPDIR`; `cd /tmp &&`
  is followed). It **only escalates, never allows**: an allow would approve the
  rest of a compound command too; a temp-only rm falls through to the
  allowlist and classifier. It fails closed — unparsable, `$VAR`, `~`,
  `xargs rm`, `-exec rm`, `sh -c "rm …"`, an rm it did not see as a command of
  its own, `rm /tmp/*` all ask. Verified live (2026-11-01, CLI 2.1.314): a hook
  `"ask"` in auto mode reaches `can_use_tool` with the reason in
  `context.decision_reason`; a temp rm runs with no card. Careful when testing
  with a scratch library under `/tmp`: its files count as temp then.
- **The same hook asks for any sync** (`shell::may_sync`), because the allowed
  `funkuino download` has a `--sync` option. "Immer erlauben" is not offered where
  the first words do not say it all (`shell::lasting_head`): behind
  `funkuino --data-dir …`, `FOO=1 …`, `sudo`, `sh -c`.
- **Load-bearing protocol detail** (do not "simplify" away): the CLI's stdin
  stays open for the whole session, with one user message per turn. Its
  permission requests (`can_use_tool`) and hook calls are answered over that same
  stdin. If it closes, they silently never come, and questions and permissions
  hang.
- **The protocol is not a public contract.** A new CLI version may change it.
  `tests/agent.rs` plays our side against a stand-in, so it cannot notice; when
  sessions fail after a CLI update, compare with what the current Python Agent
  SDK sends.
- **Sessions survive a restart.** Each is an append-only log,
  `<config dir>/agent-sessions/<id>.jsonl`: the replay events plus `{"meta"}`
  records (last wins) holding the Claude Code session id. On start they load
  dormant — no CLI process until the next message, which starts it with
  `--resume` so the agent remembers the conversation (if the CLI has since
  deleted its transcript, the session starts fresh with a notice). Cards left
  open get a `resolved` event marking them expired, and a session that was
  mid-turn becomes `interrupted`; nothing resumes on its own. Only sessions of
  the current data folder are shown (the CLI keys transcripts by cwd, so
  another folder's could not be resumed). The list shrinks only by hand: the
  trash icon (on hover, not offered while a session runs) deletes the log
  without asking. The global ws `seq` starts at the clock in ms, so it keeps
  rising across restarts and the restored seqs never collide with new ones.
- **Stopping is immediate, tabs or not.** A server waits for its open
  connections before it exits, and a tab's `/ws` only ends when its socket
  closes. So the hub closes every socket first (1001 Going Away; the tab
  reconnects with backoff to the next start), and whatever is left gets 3 s
  (`STOP_GRACE`). Jobs run as tasks, not inside requests, so nothing needs longer.
- **Frontend updates reach the page.** `page.rs` stamps `style.css`/`app.js`
  with `?v=<content hash>` and every page/asset goes out with `Cache-Control:
  no-cache`. Without that, browsers cached the assets heuristically for hours:
  a new tab (Chrome) or a re-entered URL (Safari) kept the old CSS after an
  update, so a merged UI fix looked like it had not worked. A tab left open
  across a server restart only reconnects its websocket, so it compares the
  frontend version it was served with (`<meta name="funkuino-frontend">`,
  a hash of index.html/style.css/app.js) with `/api/state` → `frontend`
  and reloads itself on a mismatch — unless something a reload would lose is
  open (typed message or URL, a print selection, edited settings, a question
  card half answered, a print service's open consent dialog). Then a banner
  holds the reload until that is done. Such state goes into `unsavedWork()` in app.js, the one place that decides.
- Server binds 127.0.0.1 only; every request needs a localhost `Host` (DNS
  rebinding would let a website read the library and the agent's sessions), and
  non-GET requests and the websocket our own `Origin` (CSRF guard for a localhost
  tool). A broken JSON body is refused, not read as empty: without its `dryRun` a
  preview would become a real sync.
- **Locks in Studio.** `card_turn` is held by whatever changes the card table,
  from the change to telling the boxes; `settings_turn` from reading the settings
  to writing them; `Jobs` reserves the active box, so a sync and a switch of boxes
  exclude each other. A changed card table replaces the live one only once saved.
- A trivial agent turn costs ~$0.27 of subscription quota (the claude_code
  system preset + this CLAUDE.md ride along on every session) — fine for intake
  runs, just don't treat the Agent tab as a free chat window.

**Looking at the UI without a browser**: `cargo run -p funkuino-dev -- shot
[bibliothek|agent|sync|karten…]` starts a Studio against a throwaway library
(seeded with one song, one Hörspiel and one album), drives headless Chrome over
CDP, and writes PNGs to `dev/shots/`. `--no-ffmpeg` hides ffmpeg from the child
so the missing-tool banner can be captured; `--keep` leaves both processes up
with the URL printed. It holds **one** browser open and clicks the tabs, rather
than calling `chrome --headless --screenshot` per view: that one-shot form
writes its file and then often fails to exit (a loop over views wedges on the
second), and it can only ever reach the landing view, since Studio's tabs are
JS with no URL routing.

## Device HTTP API (what we use)

All file management uses the same endpoints as the device's own web UI
(`http://<host>/swagger`, spec in `REST-API.yaml` in the ESPuino source). Paths
here have **no** `/SD-Card` prefix (that prefix only exists over FTP).

- `GET  /explorer?path=<dir>` → JSON `[{name, dir?}, …]`. **No sizes.** First
  element is a filesystem marker (`{"name":"/","root":"sd"}`), skip it. A missing
  directory returns 404/501 (treat as empty).
- `POST /explorer?path=<full path incl. filename>` → upload. Body is the **raw
  file bytes**; `Content-Type: application/octet-stream` is **required** (without
  it the server returns 200 but silently drops the body). Parent dirs auto-created.
- `PUT /explorer?path=<dir>` → mkdir. `DELETE /explorer?path=<p>` → delete file or
  (recursively) dir; **stops playback first**. `PATCH /explorer?srcpath=&dstpath=`
  → rename/move.
- `GET /explorerdownload?path=<file>` → download (404 if missing).
- `GET /info` → device/software/hardware/memory JSON.
- `GET /log` → the log since boot (ring buffer). Try it first for hardware
  questions: it shows what the firmware brought up, e.g. `LED: 24 LEDs via
  SPI`, port expander found, PN5180 firmware version, SD mount.
- `GET /settings` → every setting, grouped into sections (`general`,
  `equalizer`, `wifi`, `led`, `buttons`, `rotary`, `battery`, `playlist`,
  `mediahub`, `ftp`, `mqtt`, `bluetooth`, `current`).
  `POST /settings` (`Content-Type: application/json`) with one or more
  sections writes them to NVS and applies most of them live. **Not live**:
  `pauseIfRfidRemoved`, `dontAcceptRfidTwice`, `resumeOnSameRfid` (read once
  in `AudioPlayer_Init`) and `pn5180Debounce` (read at RFID task start) only
  take effect after a restart (firmware 3.2, `cd74e9b`). A
  section is written as a whole, and most missing keys become 0/false, so
  post each section exactly as GET returned it. To copy settings from one box
  to another, post `general`, `equalizer`, `led`, `buttons`, `battery`,
  `playlist`, and leave these per-box: `wifi` (hostname), `mqtt`, `ftp`,
  `current`, `battery.offsetVoltage` (calibration) and `rotary.reverse`, which
  compensates for how the encoder is wired. Verified 2026-11-23.
- Websocket `ws://<host>/ws`: `{"controls":{"action":<CMD>}}` triggers a control
  command (codes in the ESPuino source, `src/values.h`), e.g. 183 = restart,
  170 = play/pause. `{"ftpStatus":{"start":1}}` starts the FTP server.

## Device quirks (hard-won — do not relearn these)

- **mDNS is slow.** Each new TCP connection to `espuino.local` costs ~5 s of name
  resolution on macOS, and the server sends `Connection: close`. The client
  resolves the host to an IP **once** (`device::resolve_address`) → ~0.03 s per request.
  Symptom if you regress: everything takes ~5 s per call.
- **PN5180 loses a resting card briefly during playback** (observed: bursts,
  every few s to tens of s; album restarts, or short pauses with
  pauseIfRfidRemoved). NOT caused by Studio (reproduced with Studio fully off,
  Wi-Fi off, two tag types, good static range). Firmware (dev) already has the
  countermeasures: a 500 ms removal debounce ("PN5180 debounce" in the device
  web UI — raise to 1000–1500 ms if needed, restart required) and no-reset-
  while-present; if the web UI lacks that setting, the installed build predates
  the fix → OTA update first. Symptom despite debounce ⇒ dropouts >500 ms,
  most plausibly electrical (SD read bursts + amp current sagging the PN5180
  field during playback). Alternative: disable pauseIfRfidRemoved and enable
  dontAcceptRfidTwice (mutually exclusive) — kills restarts regardless of
  dropout length. Full analysis: src/RfidPn5180.cpp state machine, debounce at
  :198-206/:248-256, 100 ms command timeouts at :172-173.
  **Measured (2026-07-23, serial log, build 04f1cc1):** stable phases are
  random (4.5–66 s) but removal→re-detect is always **270–280 ms** — a
  deterministic reset→setupRF→rescan path, NOT RF recovery. Implication: the
  reader wedges (polls fail continuously) until the post-removal reset heals
  it; fix #428's no-reset-while-present prevents exactly that healing reset,
  so the debounce may never bridge the gap. Fork-patch idea: inside the
  debounce window, after ~250–300 ms of consecutive failures, do a silent
  reset()+setupRF() and keep polling — would absorb every observed event
  without declaring removal. (Old build 2b8df17 already contained #428; the
  20.7→22.7 build delta has no RFID commits — updating did not change the
  behaviour.)
  **SOLVED (2026-07-23), merged upstream as PR #444** — the fix ships in
  official `dev` prebuilts from the merge onward; devices on older builds can
  OTA a fork build (github.com/sadilek/ESPuino, branch
  `fix/pn5180-inwindow-reset`) until then. True root cause:
  after a successful read the ISO-14443 card sits SELECTed/ACTIVE and ignores
  the library's REQA polls (post-#428 nothing power-cycles it back to IDLE), so
  most polls at rest fail and only lucky field-cycles re-read; a >debounce
  unlucky streak looked like removal. Fix (commit 77bb765): poll with WUPA and
  park the card in HALT after each read (mifareHalt) → deterministic re-reads;
  plus a silent-heal fallback at the debounce boundary (commit c56ed12) that
  disambiguates wedge-vs-removal with one muted re-init sweep before ever
  declaring removal (real removal now ~0.8 s). Verified on hardware: resting
  card = silent log, no pauses/restarts; removal pauses promptly. Failed
  attempts documented in git history (v1 aadb555: extra setupRF broke the
  fast path; v2 d6d151d: healed fine but a 150 ms trigger fires on NORMAL
  sub-debounce dropout runs → constant churn). Build: PlatformIO 6.2.0a3
  (stock 6.1.19 can't resolve the pioarduino platform), env `complete`, OTA
  image `.pio/build/complete/firmware.bin`.
  **Upstream/forum state (researched 2026-07-23):** chronic issue since 2024
  (forum thread 3454, reports through 04/2026); PR #428 is the latest partial
  fix, no issue tracks persistence after it. PN5180-Library author (tueddy,
  ATrappmann/PN5180-Library#48) confirms the chip goes unresponsive after a
  corrupted response and needs an RF-field off/on — i.e. wedge-until-reset is
  real. Reported hardware factors: Neopixel ring near the reader (EMI, badly
  degrades range), feed PN5180 with 5 V not 3.3 V, lower rfidGain, module
  quality variance. Our 275 ms instrumentation is more precise than anything
  posted upstream — worth a #428 comment / forum post (draft on request).
  **Restarts despite #444 (2026-11-23, Katharina's box, firmware 3.2
  `cd74e9b`):** one card (`9a-f4-d8-06`, a 4-byte-UID tag like the Sams
  cards, unlike the NXP `04-…` majority) was lost ~1 s after every read, the
  silent heal mostly gave up, and the reader re-found it only after 3–30 s —
  i.e. real read failures even right after a reset, not the HALT/REQA issue
  #444 fixed. With `pauseIfRfidRemoved` *and* `dontAcceptRfidTwice` both off,
  every re-detection is a fresh card apply (`xQueueSend` regardless), so the
  album restarted at track 1 every few seconds. Fix chosen with the owner:
  `dontAcceptRfidTwice` + `resumeOnSameRfid` on both boxes (in 3.2 the lock
  is released once the playlist finishes, so the same card restarts a
  finished album and resumes a paused one). `pauseIfRfidRemoved` would have
  paused for seconds at every dropout instead. The PN5180 has no sensitivity
  setting in the web UI (`mfrc522Gain` is MFRC522-only); TX/RX tuning would
  need a firmware fork. Diagnose from `GET /log`: `wedge/removal suspected` +
  `silent heal gave up` followed by a new `RFID-Karte erkannt` of the same tag.
- **Device traffic degrades playback.** Uploads and even recursive listings
  contend with active playback for Wi-Fi and SD on the ESP32 — the audio
  stutters until the traffic stops (observed live: a background sync test made
  a running Hörspiel skip repeatedly). The device cannot be asked whether it is
  playing, so never run device-touching tests or background jobs unprompted;
  assume a child may be listening and let the user time real syncs.
- **One storage operation at a time.** Upload sequentially. **Never half-read a
  streaming download** (`stream=True` + early `close()`): it wedges the SD writer
  and the next upload fails with HTTP 500. This — not FTP — was the cause of
  earlier upload failures. The client never does streaming reads.
- **No cheap remote file size.** Listing omits sizes; `HEAD /explorerdownload`
  returns a stale/constant length; a real GET means downloading the whole file.
  Hence the local manifest for change detection.
- **FTP is not useful here** and is **not used**:
  - The firmware's FTP lib (`Joe91/ESP-FTP-Server-Lib`) `LIST`/`MLSD` return only
    `.`/`..` (no file enumeration) and `SIZE` is unimplemented → can't diff.
  - It mounts storage under a virtual `/SD-Card/…` root (HTTP uses `/…`).
  - It must be re-enabled after every reboot.
  - It does **not** interfere with HTTP uploads (uploads return 200 with FTP on
    or off).
  - Enable it (if ever needed) with websocket `{"ftpStatus":{"start":1}}` — works
    any time. The control command `CMD_ENABLE_FTP_SERVER` (150) instead only works
    within 30 s of boot (a deliberate "child protection" in `src/Cmd.cpp`).
- Restarting drops the connection and takes ~10–20 s (Wi-Fi reconnect) to come
  back; FTP is off again afterwards.
- **Unicode NFC vs NFD.** macOS gives local filenames in decomposed form (NFD);
  the device stores them composed (NFC). `files::join_remote` normalises every remote
  path to NFC so accented names match (else every "Frühling"/"schönsten" file
  looks missing). Files uploaded to the device by *other* tools in NFD can leave
  a second, byte-distinct folder that looks identical in the web UI (we saw an
  orphan NFD "Die schönsten Herbstlieder" alongside the real NFC one). Because we
  normalise, `--delete` cannot see such NFD-orphan folders — clean them manually
  (list root, find the entry whose codepoints are decomposed, `DELETE` it).
  macOS junk (`._*`, `.DS_Store`) on the device *is* removed by `--delete`.
- The web UI's file tree caches; after cleaning up on the device, reload it or it
  shows stale duplicates.

## The wheel

The distribution for Linux, published on PyPI as **funkuino**, so the documented
install is `pipx install funkuino`. It holds the compiled binary and no Python
code: maturin (`bindings = "bin"` in `pyproject.toml`) wraps it. We kept PyPI
because that one command works alike everywhere and brings yt-dlp along as a
dependency; pipx puts it next to our binary, where `ytdlp.rs` looks first.

- **One wheel per platform**, unlike the Python version's single one: build Linux
  x86_64 and aarch64 plus macOS arm64 (see *Releasing*). Where no wheel fits, pip
  builds from the sdist and needs a Rust toolchain.
- **What the sdist holds is the `include` list in `Cargo.toml`**, spelled out and
  anchored. Without it, build output under `mac/build/` went in.
- The README is the long description, which is why its links and images are
  absolute URLs: relative ones break on PyPI.
- ffmpeg is the user's to install — see the ffmpeg note under *Layout*.
- **Windows** type-checks (`cargo check --target x86_64-pc-windows-msvc`) but has
  never been run; WSL is the documented way.

## macOS app (`mac/`)

Studio packaged as a double-clickable app, distributed as a notarised DMG (not
the App Store: the sandbox cannot read a library the user points at anywhere,
and yt-dlp must stay updatable, which App Store rules forbid).

```
mac/Funkuino/FunkuinoApp.swift   # the whole shell: window, server child, drag, reload
mac/Makefile                     # build, sign, notarise, DMG — `make release`
mac/Info.plist.in                # template; the Makefile fills in name and version
mac/ffmpeg.sh                    # builds the ffmpeg in the bundle
mac/ytdlp.sh                     # fetches the yt-dlp in the bundle (pinned)
```

The icon is drawn by `funkuino-dev icon` from the wordmark's wave motif. Everything
the shell starts sits in `Contents/Resources/bin`: `funkuino`, `ffmpeg`,
`ffprobe`, and `yt-dlp` with its `_internal/`. That folder goes first on the
child's PATH, ahead of any Homebrew copy.

- **The shell holds no logic.** It starts `funkuino studio` on a free localhost
  port as a child process and shows it in a WKWebView once it answers, so the
  app can be dropped without touching the tool. Page and window are joined:
  no native title bar (it would repeat the wordmark), the header doubles as the
  title bar and reports drags via `?shell=mac` — see *Commands* in style.css.
- **Never let the server outlive the app**: the shell handles SIGTERM/SIGINT,
  and `FUNKUINO_EXIT_WITH_PARENT` makes the server exit when its parent
  disappears (covers a crash or a force-quit). An orphan keeps the port and the
  device websocket.
- **yt-dlp is the project's own macOS build** (`mac/ytdlp.sh`), pinned by version
  and checksum. **Bump it for every release**: sites change and an old yt-dlp
  stops working. The script drops duplicate copies of `Python.framework`, which
  codesign rejects because the archive lost their symlinks, and thins the
  binaries to this architecture. The Claude Code CLI is *not* in the bundle: the
  agent is optional and its CLI is the user's to install.
- **ffmpeg is built from source** (`mac/ffmpeg.sh`, ~10 MB, ffmpeg 7.1.1 +
  libmp3lame, both pinned by checksum): there is no official macOS binary, and
  Homebrew's is dynamically linked against 25 libraries (57 MB) and configured
  `--enable-gpl`. Ours is static, links only system frameworks, stays LGPL, and
  enables exactly what prepare.rs and yt-dlp call — **no network support**,
  since yt-dlp downloads by itself and hands over local files. Verified
  against Homebrew's on the real pipelines (cover extract/embed/scale, concat
  with `-c copy`, the spoken intro, m4a and webm/opus decode).
  **Thumbnails need the `webp` and `png` decoders** (YouTube serves WebP):
  0.2.0 shipped without both — `png` needs zlib, which `--disable-autodetect`
  hides, and configure drops a component with a missing dependency *without
  failing* — so every download in the app lost its card cover while checkouts
  (Homebrew ffmpeg) were fine. Hence `--enable-zlib` and the check at the
  end of the script, which fails the build when a requested decoder is missing. yt-dlp's
  `--embed-cover` conversion additionally needs the `mjpeg2jpeg` bsf.
- **One architecture per build.** ffmpeg is built for the machine it is built
  on, and shell, program and yt-dlp match it. An Intel build is the same
  `make release` on an Intel Mac.
- **Signing** batches yt-dlp's dozens of `.so` files into few codesign
  calls (each invocation costs a timestamp round-trip). The disk image needs
  its own signature *and* notarisation — an unsigned but notarised DMG is
  rejected with "no usable signature". Stapling retries: Apple's ticket service
  lags its own "Accepted" by minutes.
- **Testing a fresh install**: `--config-dir` / `--data-dir` (see *Code, data and
  config folders*) point a run at scratch directories. Only a quarantined copy
  exercises Gatekeeper — plain `cp` does not set the attribute, so nothing is
  checked; `xattr -w com.apple.quarantine "0083;00000000;Safari;" <app>`
  simulates a download.

## Releasing

One version: `Cargo.toml` owns it, and the wheel and `mac/Makefile` read it from
there.

1. Bump `version` in `Cargo.toml` (and run a `cargo build`, so `Cargo.lock`
   follows), bump yt-dlp in `mac/ytdlp.sh`, commit. **PyPI versions are
   immutable** — a mistake costs a new number, it can never be overwritten.
2. Build the wheels into `dist/`. macOS and the sdist, in a scratch venv with
   `maturin` and `twine`: `maturin build --release --sdist --out dist`. Linux,
   once per architecture (`linux/amd64`, `linux/arm64`; the foreign one is
   emulated and slow):
   `docker run --rm --platform linux/amd64 -v "$PWD":/io ghcr.io/pyo3/maturin
   build --release --out dist`. Its image does not have to know this repo's Rust
   version, but it must be at least `rust-version` in `Cargo.toml`.
3. **List the sdist before uploading**: `tar -tzf dist/*.tar.gz`. An earlier
   packaging setup once pulled the private overlay checked out beside this repo
   (`private/scripts/…`) into the archive. The `include` list prevents that now,
   but a publish cannot be taken back, so look at the file list every time.
4. `twine check --strict dist/*`, then `twine upload dist/*`. TestPyPI is a
   *separate* registry with its own account, and `~/.pypirc` has only `[pypi]`;
   a rehearsal there needs that set up first. Cheaper substitute, and what was
   actually done for 0.1.0: install the built wheel into a throwaway venv and
   run it before uploading.
5. The app: `make release` in `mac/` (needs `DEV_ID` and `NOTARY_PROFILE`) —
   signs, notarises, staples, and produces the signed DMG. One architecture per
   build, so an Intel DMG means the same target on an Intel Mac. On the
   maintainer's Mac: `DEV_ID="Developer ID Application: DANIEL ALEXANDER DR.
   SADILEK (X222MTUFTP)" NOTARY_PROFILE=funkuino`. The profile lives in the
   data-protection keychain, so `security find-generic-password` does not see
   it; `xcrun notarytool history --keychain-profile funkuino` proves it works.
6. Attach the DMG(s) to the GitHub release. Then install the *published* wheel
   somewhere clean (`pipx install funkuino` in a container) before announcing
   it — the artifact on PyPI is what users get, not the one in `dist/`.
7. Finally, install `Funkuino.app` from the signed DMG
   (`mac/build/Funkuino-<version>-<arch>.dmg`) into `/Applications`, replacing
   the old version there, so the app in daily use is the one that was shipped.

**Why this stays local** (decided 2026-08-03, revisit if it chafes): moving it
to GitHub Actions would mainly buy the Intel DMG, since `macos-13` runners
still exist and the repo is public so macOS minutes are free. The price is the
Developer ID certificate and an App Store Connect key living in repository
secrets, where anything the workflow runs can sign in your name — worth it only
with tag-only triggers and an environment protection rule.

## Roadmap / notes

- **Optional custom firmware:** the single most useful change would be adding a
  `size` field to the `GET /explorer` listing (`entry["size"] = file.size()` in
  `src/Web.cpp`). That would give bulk remote sizes in one fast call and let the
  mirror drop the manifest for true stateless size-based diffing. Would require
  building/flashing (or OTA) a fork.
- **Firmware fork idea: stable battery gauge (state-based coulomb counting).**
  Background (example setup): a LiFePO4 pack (3.2 V / 6000 mAh, protected;
  charge end 3.65 V), indicator sliders set to 2.9 V (one LED) / 3.3 V (all
  LEDs) / 3.0 V (warning) — correct for the chemistry. The encoder-click LED
  gauge jumps randomly (20–24 of 24 LEDs at nominally 93 %) because
  `Animation_BatteryMeasurement` (`src/Led.cpp`) takes a fresh unfiltered
  voltage reading per click and maps it linearly (`Battery_EstimateLevel`,
  `src/BatteryMeasureVoltage.cpp`): with a 0.4 V window one LED ≈ 17 mV, while
  load transients (Wi-Fi, SD, the lit ring itself) move the voltage 30–70 mV;
  on the flat LiFePO4 plateau (3.2–3.3 V covers ~20–90 % SoC) voltage says
  almost nothing anyway. The web UI's "Zeitabstand der Messung" only drives the
  cyclic warning/MQTT check (`Battery_Cyclic`), not the click gauge. Planned
  approach — voltage-anchored coulomb counting in software (how real fuel
  gauges work, minus the current sensor):
  - Per-state current table (deepsleep ~2–5 mA, idle+Wi-Fi ~70–100 mA, playback
    ~130–200 mA, plus ~5–15 mA per lit LED); integrate `mAh += I(state)·Δt` in
    `Battery_CyclicInner`; SoC = 1 − used/6000. Persist counter to NVS every
    few minutes and on shutdown (flash wear).
  - **Anchors fix drift** (voltage IS meaningful at the curve's ends): >3.4 V
    sustained ⇒ charging; back-to-plateau after ≥3.4 V (or ≥3.4 V at boot) ⇒
    reset SoC = 100 %. <3.0 V under light load ⇒ clamp ~10 % (the knee).
    Even ±20 % table error ⇒ only ~3 % SoC drift per 10 h between anchors.
  - Minimal version (80 % of the value): single average current + "hours since
    full anchor" — monotone, reproducible display. Full version can
    self-calibrate the table from counted mAh over a full→knee cycle.
  - Sanity-clamp raw readings: observed live (2026-07-23) a stuck 10.42 V
    reading that persisted until reboot — impossible for the cell AND beyond
    the measurement chain's ~4.4 V full scale (300k/100k divider, ADC_0db,
    GPIO 35 = ADC1), i.e. wedged ADC/driver state, not noise. The gauge must
    reject values outside ~2.5–3.7 V instead of displaying them.
  - New module behind the existing `Battery_EstimateLevel()` interface so LED
    ring, web UI and MQTT pick it up unchanged. During charging only "charging"
    can be shown (charge current unknown). Real per-cent accuracy would need a
    fuel-gauge chip (LC709203/MAX17048) — hardware change, out of scope.
