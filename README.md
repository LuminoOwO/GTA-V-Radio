# GTA V Radio

Rebuilds the GTA V radio stations from audio you exported from **your own copy** of the game,
and streams every station on your local network like internet radio.

- Stations run **live**: all of them keep going in the background, so tuning in drops you
  into whatever is on air right now, just like in the game.
- Music stations are assembled on the fly the way the game does it: songs, DJs talking over
  song intros (music ducks under the voice), station IDs, DJ chatter, time-of-day lines,
  and regular ad / news breaks.
- Talk stations rotate their shows with ad breaks; the continuous mix stations are positioned
  by the wall clock.
- Each station is a separate stream in many formats, including lossless FLAC.
- Global switch for ad breaks.
- Simple window (plus a headless mode for servers), portable: the program keeps its settings
  and the copied sounds in the folder it lives in.

> **No game audio is included in this repository, and none will be.** You need a legitimately
> owned copy of GTA V and have to export the audio yourself. Keep the streams on your own
> network for your own listening; don't expose the server to the internet.

---

## 1. What the program expects

The program reads the radio audio as exported with **OpenIV** ("Export to openFormats") from
the PC **Legacy** edition (`x64/audio/sfx/*.rpf`). Audio files can be `.flac`, `.wav`, `.ogg` or
`.mp3`; FLAC is recommended. Only these folders are used:

```
sfx/
├── RADIO_01_CLASS_ROCK/          one folder per station (RADIO_01 … RADIO_18)
│   ├── <song_name>/              one folder per song …
│   │   └── <SONG_NAME>.flac      … containing exactly one audio file
│   ├── intro/                    DJ lines that play over the start of a song
│   │   └── <SONG_NAME>_01.flac   name = song folder name + _NN
│   ├── general/                  DJ chatter between songs   (GENERAL_NN)
│   ├── time/                     time-of-day lines          (MORNING_NN, EVENING_NN, NIGHT_NN)
│   ├── to/                       lead-ins to breaks         (TO_AD_NN, TO_NEWS_NN)
│   ├── id_01/ … id_NN/           station jingles, one file each
│   └── mono_solo_01/ …           longer DJ monologues, one file each
├── RADIO_05_TALK_01/             talk stations: id_NN/ + one mono_<show_name>/ folder per show
├── RADIO_07_DANCE_01/            continuous-mix stations: a single folder with one long file
├── RADIO_13_JAZZ/                mixes split into parts: <part>/ folders holding two files
│   └── <part_N>/0x….flac  0x….flac   (played together, see "Split mixes" below)
├── RADIO_ADVERTS/                shared adverts: one (mono_)adNNN_<name>/ folder per ad
├── RADIO_NEWS/                   shared news bulletins: one mono_news_NN/ folder each
└── RESIDENT/…/RADIO_STATIC_LOOP.flac   (optional) static played when tuning in
```

How each folder is used:

| Folder | Used as |
|---|---|
| song folders (`<name>/<NAME>.flac`) | the songs |
| `intro/<SONG>_NN` | DJ talks over the first seconds of that song (~50 % of the time), music ducks |
| `id_NN/` | jingle between songs and after every break |
| `general/`, `time/`, `mono_solo_NN/` | DJ lines between songs; `time/` follows your local clock |
| `to/TO_AD_NN`, `to/TO_NEWS_NN` | lead-in to an ad break / news bulletin (every 2–4 songs) |
| `RADIO_ADVERTS/`, `RADIO_NEWS/` | shared by every station |
| `mono_<show>/` on talk stations | the shows, rotated with ad breaks |
| a station with one single long file | a continuous mix, aligned to the wall clock |
| two `0x…` files per folder | one part of a split mix (WorldWide FM, FlyLo FM) |

Anything else in your export is ignored and not copied. Station names are only used for display
(`RADIO_02_POP` → "Non-Stop-Pop FM", and so on); unknown `RADIO_*` folders still work.

### Exporting (short version)

1. Install the **Legacy** edition of GTA V. With Epic + [Heroic](https://heroicgameslauncher.com/)
   / legendary you only need the audio:
   `legendary install <app-name> --prefix GTA5.exe --prefix x64/audio/ --game-folder <dir>`
   (about 17 GB instead of 120 GB).
2. Point OpenIV at that folder, open each `x64/audio/sfx/RADIO_*.rpf`, select all `.awc`
   files and use **Export to openFormats** into a folder of the same name. Do the same for
   `RESIDENT.rpf` if you want the tuning static.
3. Optional: convert the WAVs to FLAC to halve the size (lossless).

The Enhanced edition's audio cannot be decoded by OpenIV at the moment.

## 2. Building

Needs a Rust toolchain (`rustup`) and a C compiler (for the bundled LAME MP3 encoder).

```bash
sudo apt install build-essential     # Debian/Ubuntu/Mint
cargo build --release
cp target/release/gta-radio ~/somewhere/GTA-V-Radio/
```

Optional at runtime: **ffmpeg** with libopus / libvorbis enables the Opus, Vorbis and AAC
streams. FLAC, WAV and MP3 are built in.

## 3. Using it

Start `gta-radio`. In the window:

1. **Sound library** – choose the exported `sfx` folder (or its parent) and press **Import**.
   Only the files listed above are copied into `library/` next to the program, then indexed.
2. **Stream server** – pick address/port and press **Start**. Other devices use the shown
   `http://<your-ip>:8000/` address.
3. **Stations** – what's on air, listener counts, *Copy URL* / *Play* per station.

Settings are stored in `settings.json` next to the program. If that folder isn't writable the
program uses `~/.local/share/gta-radio` instead (or pass `--data <folder>`).

### Headless / command line

```bash
gta-radio --import /path/to/export/sfx     # copy + index the sounds
gta-radio --headless --port 8000           # run the server without a window
gta-radio --list                           # what was found
gta-radio --schedule "blue ark"            # what's coming up on a station
gta-radio --render 600 --station 3 --out drive.wav
gta-radio --no-ads | --ads                 # turn ad/news breaks off/on (remembered)
gta-radio --library /path/to/export/sfx    # use the export directly instead of importing
gta-radio --help
```

### Stream URLs

| URL | |
|---|---|
| `/` | tiny web player: pick a quality once, switch stations with one click (works on phones) |
| `/stations` | plain HTML page: all stations, what's on, every stream link |
| `/stream/<station>/<format>` | the stream, e.g. `/stream/radio-los-santos/flac` |
| `/playlist/<format>.m3u` | all stations as one playlist – open it in VLC/mpv and skip between stations like the radio wheel |
| `/status.json` | now playing on every station |
| `/health` | `ok` (for health checks) |

Formats:

| id | |
|---|---|
| `flac` | FLAC, lossless (16-bit, at the source sample rate) |
| `wav` | uncompressed 16-bit PCM |
| `mp3-320` `mp3-256` `mp3-192` `mp3-128` `mp3-96` `mp3-64` `mp3-32` | MP3 (built in) |
| `opus-256` `opus-160` `opus-128` `opus-96` `opus-64` `opus-32` | Ogg Opus (needs ffmpeg) |
| `vorbis-q8` `vorbis-q6` `vorbis-q4` `vorbis-q2` | Ogg Vorbis (needs ffmpeg) |
| `aac-256` `aac-192` `aac-128` `aac-64` | AAC/ADTS (needs ffmpeg) |

MP3 and AAC streams send ICY metadata, so players show the station and what's playing.
Add `?nostatic` to a stream URL to skip the tuning static.

### Options worth knowing

- **Ad breaks** (checkbox / `--no-ads`): off = songs and shows are only separated by station
  IDs. Takes effect at the next break on every station, also while streaming.
- **Split mixes as L/R** (`--pairs stereo|mix`): WorldWide FM and FlyLo FM parts are exported as
  two files. By default they're joined as left + right channel; if that sounds wrong
  (one side missing, things doubled), switch to `mix`, which layers them instead.

## 4. Running it on a server

The server needs no window and no display. Build it without the GUI
(`cargo build --release --no-default-features`, a ~3 MB binary that only needs libc), or use
the container. Either way the sounds don't have to be copied: point the server at your
exported `sfx` folder (or at a `library/` folder made with `--import`); it only reads from it.

### Docker / Podman

```bash
git clone https://github.com/LuminoOwO/gta-v-radio && cd gta-v-radio
# edit compose.yaml: set the path to your exported sfx folder
docker compose up -d --build
docker compose logs -f
```

Or without compose:

```bash
docker build -t gta-radio .
docker run -d --name gta-radio --restart unless-stopped -p 8000:8000 \
  -v /path/to/GTAV_audio_flac/sfx:/library:ro \
  -v gta-radio-data:/data \
  -e GTA_RADIO_ADS=1 -e TZ=Europe/Berlin \
  gta-radio
```

A prebuilt image (amd64 + arm64, e.g. for a Raspberry Pi) is published by the GitHub
workflow: `ghcr.io/luminoowo/gta-v-radio:latest`. It contains only the program.

| Path in the container | |
|---|---|
| `/library` | your exported sounds, mounted read-only |
| `/data` | `index.json` (durations cache) and optional `settings.json` |

Build without ffmpeg for a much smaller image (FLAC, WAV and MP3 only):
`docker build --build-arg WITH_FFMPEG=0 -t gta-radio .`

The container has a health check (`gta-radio --healthcheck` → `GET /health`), stops cleanly on
`docker stop`, and logs listeners connecting/leaving. Set `TZ` so the morning/evening DJ lines
match your clock. With the default port mapping, the web page lists the container's internal
address; use the address of your server instead (or `network_mode: host`).

### systemd (no container)

```bash
cargo build --release --no-default-features
sudo install -Dm755 target/release/gta-radio /opt/gta-radio/gta-radio
sudo cp contrib/gta-radio.service /etc/systemd/system/
sudo systemctl edit gta-radio        # override GTA_RADIO_LIBRARY=/your/sfx/folder etc.
sudo systemctl enable --now gta-radio
journalctl -fu gta-radio
```

The unit runs as a throwaway user that can only write to `/var/lib/gta-radio`.

### Configuration

Everything can be set by environment variable (handy for containers) or option; options win:

| Variable | Option | Default | |
|---|---|---|---|
| `GTA_RADIO_LIBRARY` | `--library <dir>` | `<data>/library` | exported `sfx` folder or imported library |
| `GTA_RADIO_DATA` | `--data <dir>` | next to the program | `index.json`, `settings.json` |
| `GTA_RADIO_PORT` | `--port <n>` | `8000` | |
| `GTA_RADIO_BIND` | `--bind <addr>` | `0.0.0.0` | |
| `GTA_RADIO_ADS` | `--ads` / `--no-ads` | on | ad and news breaks |
| `GTA_RADIO_PAIRS` | `--pairs stereo\|mix` | `stereo` | WorldWide FM / FlyLo FM parts |

`--no-save` keeps options from being written to `settings.json` (the container uses it).

## 5. How it works

- `library.rs` – import (copy) and indexing; durations cached in `index.json` in the data folder.
- `engine.rs` – one endless, real-time timeline per station; a mixer with fades and ducking;
  a renderer per station that only runs while someone listens, broadcasting to all listeners.
  The engine runs at the sample rate most of your audio already has, so nothing is resampled
  unless it has to be (FLAC streams are bit-exact to the mix).
- `decode.rs` – decoding (symphonia), seeking, channel mapping, a windowed-sinc resampler.
- `stream.rs` – the HTTP server and the encoders; `player.html` is the web player.
- `gui.rs` – the window (egui).

Known limits: the game knows exactly where each song's vocals start; the export doesn't contain
that, so DJ intros start 1–2.5 s into the song and may sometimes overlap vocals.

## Legal

This is a fan-made tool and is not affiliated with Rockstar Games or Take-Two Interactive.
Grand Theft Auto and all station names are trademarks of their respective owners. The program
contains no game content; it only plays audio you exported from a copy you own. Keep streams
private to your own network.

MP3 encoding uses LAME (LGPL), compiled into the binary via the `mp3lame-encoder` crate.
