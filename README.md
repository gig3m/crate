# Crate

A Plex, Jellyfin and local music player for the Linux desktop, built for [Omarchy](https://omarchy.org)
(Arch + Hyprland) and at home on any Wayland or X11 desktop with PipeWire.

Crate brings your music libraries together with a native GPU-rendered interface,
gapless and bit-perfect playback through PipeWire, and the parts of Plex that
make a big library fun: radio, sonic similarity, mixes, lyrics and history.

![Home](docs/screens/home.png)

## Features

- **Playback that respects the music**: gapless across FLAC, ALAC, MP3, AAC
  (MP4 edit lists) and Opus; bit-perfect when PipeWire is allowed to follow the
  file's sample rate (the Signal path panel shows exactly what happens to the
  samples); optional loudness leveling (track / album / smart), crossfades
  between albums, a ten-band EQ with AutoEQ headphone presets.
- **Your library, browsable**: albums (grid or list, sort, filter by genre,
  mood, decade or rating), artists, album pages with disc headers and editions,
  playlists you can create, rename, reorder and delete, history, most played.
- **Discovery**: Plex stations and mood/decade radio, artist mixes, "sonically
  similar" albums and artists, Sonic Adventure (a path between two tracks), a
  Guest DJ that slips in sonically close tracks.
- **Now Playing**: synced lyrics (when Plex has them), a queue page with
  reorder, remove, clear and "stop after this track / album", live
  visualizers on the track bar.
- **Away from home**: streams originals on your LAN or tailnet; elsewhere,
  optional remote quality limits request Opus from Plex or MP3 from Jellyfin.
- **Offline**: keep albums on disk; they play even when the server can't be
  reached.
- **Desktop citizen**: MPRIS (media keys, the Omarchy bar), follows your
  Omarchy theme if you like, a command palette (Ctrl K), resumes where you
  left off, pins in the sidebar.

| Album | Now Playing | Queue |
|---|---|---|
| ![Album](docs/screens/album.png) | ![Now Playing](docs/screens/np.png) | ![Queue](docs/screens/queue.png) |

## Install

Requirements: a 64-bit Linux desktop (x86_64 or aarch64; Wayland or X11)
with glibc 2.39 or newer (Arch, Fedora 40+, Ubuntu 24.04+, Debian 13+) and **PipeWire**, the
**Opus** and **xkbcommon** libraries (`pipewire opus libxkbcommon-x11` on Arch,
`libpipewire-0.3-0 libopus0 libxkbcommon-x11-0` on Debian/Ubuntu), a GPU with
Vulkan, and music in a local folder, Plex or Jellyfin. Plex Pass unlocks
sonic analysis on compatible Plex servers.

### One line

```sh
curl -fsSL https://raw.githubusercontent.com/gig3m/crate/main/install.sh | sh
```

This downloads the latest release for your machine (x86_64 or aarch64) into
`~/.local` (no root), adds Crate to your app launcher, and installs the command `crate-player`. Run it again to update;
`… | sh -s -- --uninstall` removes it (your settings stay in `~/.config/crate`).

### From source

You need a recent Rust toolchain and the development headers for PipeWire,
Opus, xkbcommon, Wayland, X11 and libclang (`pipewire opus libxkbcommon-x11 libxcb
wayland clang pkgconf` on Arch; on Ubuntu 24.04 see the package list in
`.github/workflows/ci.yml`). PipeWire 0.3.49 or newer is required.

```sh
git clone https://github.com/gig3m/crate && cd crate
cargo build --release
packaging/install.sh            # or: packaging/install.sh --uninstall
```

## First run

Choose a music source. To add another, choose **Music sources…** from
the gear menu. This closes the player and opens setup. You can also run
`crate-player --sources` with the player closed.

- **Local folder** — Enter an absolute path. Crate scans subfolders for
  FLAC, ALAC, MP3, AAC, Vorbis, Opus and WAV files. It reads tags and
  embedded JPEG or PNG covers, and checks for folder art such as
  `cover.jpg`. Symlinks are skipped. Removing a source preserves the files.
  If you replace a drive or convert a mounted subfolder to a regular folder,
  add the same path again through **Music sources… → Local folder** to accept
  the new layout. Crate keeps the previous catalog if the replacement scan
  finds no readable music. Reconnect any nested drives before re-adding
  the folder so their tracks are included in the new layout.
- **Jellyfin** — Enter the server URL, username and password. Include the
  base path if there is one. Remote servers require HTTPS. On a trusted LAN,
  HTTP sends the password and session token in clear text. Crate saves the
  session token and server details in `~/.config/crate/sources.toml` with
  owner-only permissions. Removing the source forgets the local sign-in.
  If the session expires, sign in again through **Music sources… → Jellyfin**
  with the same server and account. You can leave the existing entry in place.
- **Sign in with Plex** — Approve the code in your browser and select a music
  library. You can also enter a server address and token by hand. Crate
  saves the account in `~/.config/crate/account.toml` with owner-only
  permissions. It contacts plex.tv for sign-in and discovery.

Use **Albums → + Filter → Source** to browse one collection. In a combined
library, Crate prefers a unique local lossless copy when track metadata and
duration match. It groups matching Jellyfin and local albums when every
track matches in order and the release years agree. The source filter
keeps the individual editions accessible. Plex radio and sonic analysis
require Plex items.

A playlist containing tracks from one Jellyfin server is created there.
Plex-only playlists stay on Plex. Local and mixed playlists, local ratings
and listening history are saved in Crate's SQLite catalog. Rating a
Jellyfin item marks it as a favorite. Clearing the rating removes the
favorite. Playback progress is reported to the track’s server.

The optional AutoEQ browser downloads its index and selected profiles from
GitHub (raw.githubusercontent.com). Plays, ratings and playlist changes are written to your server like
any Plex player's, so they show up in other Plex apps (and Last.fm, if your
server scrobbles).

Crate keeps pins, the resume queue and streaming caches separate for each
Plex account, library and set of Jellyfin users. Changing a Plex token or
adding or removing a Jellyfin account selects a separate set of saved state,
including the SQLite catalog and offline index. Restoring the previous
account combination makes its data available again. Older
unscoped pins and resume files stay in `~/.config/crate` and are not imported
automatically. If the old queue and pins belong to the saved sign-in, close
Crate and run `crate-player --import-legacy`. It copies the original files into
the saved library and skips any file already present there. This command
ignores environment sign-in overrides. Albums you explicitly keep offline
remain on disk until removed.

If Crate can't verify Plex at startup, it opens offline and retries
automatically. Crate checks the saved server ID before reconnecting. With
a manual address and no server ID, it checks for a Plex identity at that
address. Reconnecting refreshes Home and the library and resumes downloads.

## Audio output

System default follows PipeWire routing. If you select a specific device,
Crate asks PipeWire to keep playback on that device. If output is lost,
reconnect the device or choose another in Settings, then press **Play**
to resume from the saved position.

## Library refresh and offline files

Crate watches local music folders while it runs. It groups file changes
and updates the affected tracks. Moving a folder or receiving too many
events at once triggers a scan of that source. If your filesystem does
not report changes, choose **Refresh library** in the gear menu to scan
all sources. Crate shows the cached catalog while checking for updates. Once the
catalog is ten minutes old, returning to Crate or opening Albums or Artists
triggers a background refresh. A failed refresh leaves the current list in place.
An unreadable subfolder shows a warning on Home. Crate keeps its cached rows
and refreshes readable folders on the normal schedule.

On the Offline page, choose **Check files** when downloads are idle to find
missing, unreadable, truncated or changed tracks. Crate compares each file with the size
and SHA-256 checksum recorded during download. The first check of older files
records a baseline and cannot detect earlier corruption. Choose **Retry**
on an affected album to replace missing or damaged tracks. After reconnecting
a drive, run **Check files** again to recognize restored files.

## Search

Press **Ctrl K** to search cached albums and artists, local and Jellyfin
tracks, and results from Plex.
Start with `@` to search artists only. Local search ignores accents and allows
one typo per word of four or more characters, including swapped letters.
For example, “drak sied” finds “The Dark Side of the Moon”.
While Plex is still searching, use an arrow key to select a possible match
before pressing Enter, or click the match directly.

Plex adds more results, including tracks, when it responds. If Plex is
unreachable, you can still search a previously loaded catalog. Offline
playback requires a local copy of the music.

## Keys

| Key | Action |
|---|---|
| Space | Play / pause |
| N / P | Next / previous |
| ← / → | Seek back / forward |
| F | Now Playing |
| L | Lyrics |
| Q | Queue |
| = / - | Volume up / down |
| 1–5 | Rate the playing track |
| Ctrl K | Command palette and search |
| G H / G S | Home / Stations |
| J / K, Enter, X | Move, open, mark (album grid and album pages) |
| R | Radio from the marked albums |
| Esc | Back |

## Settings

Most settings are in the app (Settings, from the gear). They're stored in
`~/.config/crate/config.toml`; one has no switch in the app:

```toml
# Keep the streamed-track cache somewhere else (default ~/.cache/crate/audio).
audio_cache = "/path/to/a/fast/drive"
```

Bit-perfect playback needs PipeWire to be allowed to change sample rate.
Settings → Signal shows whether it is, and copies a ready-made setup prompt for
your coding agent if it isn't.

## Building on it

`cargo clippy --all-targets` and `cargo test` are the checks. The audio engine
lives in `src/audio` (a library crate, `crate_audio`); the UI is
[GPUI](https://www.gpui.rs) with [gpui-component](https://github.com/longbridge/gpui-component);
decoding is [Symphonia](https://github.com/pdeljanov/Symphonia) plus libopus.

## License

Apache-2.0. See [LICENSE](LICENSE). The bundled Inter font is under the SIL Open
Font License (`assets/fonts/LICENSE.txt`). Crate isn't affiliated with Plex.
