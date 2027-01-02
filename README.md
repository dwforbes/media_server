# mediaserver

Two Rust applications sharing one SQLite catalog:

- **media-server** — a UPnP AV MediaServer (ContentDirectory:1) that serves audio/video
  straight from disk over HTTP (byte-range seeking, no transcoding). Its entire catalog
  comes from the database; it never walks the filesystem.
- **media-scanner** — a daemon that watches source folders (FSEvents + periodic full
  reconcile) and maintains the database: the raw file list plus locally-extracted
  attributes (title, year, genre, artist/album, series/season/episode, duration,
  resolution, codecs), artwork, and skippable intro/credits segments (see
  "Skip intro / skip credits" below).

They are deliberately separate binaries. The shared-database complexity is handled by the
`media-db` workspace crate — single source of truth for schema, migrations, and queries —
while the two apps build, deploy, and restart independently.

## Layout

```
crates/media-db        shared library: schema, migrations, models, queries
crates/media-scanner   the watcher/extractor daemon
crates/media-server    the UPnP server
crates/media-enrich    optional: TMDB/IMDb enrichment (.nfo sidecars, posters, ...)
crates/media-title     inspect/neutralize embedded container titles (see below)
crates/media-announcer SSDP relay beacon for other network segments (see below)
media-scanner.example.toml   example configs — copy to media-scanner.toml /
media-server.example.toml    media-server.toml (gitignored) and edit
deploy/                systemd units; the Windows build and installer; the macOS announcer's update script
```

## Build & run

```sh
cargo build --release

# 1. Copy the example configs and set your source folders ([[roots]] with
#    kind movies / music / tv). The copies are gitignored — pulls never
#    touch them.
cp media-scanner.example.toml media-scanner.toml
cp media-server.example.toml media-server.toml

# 2. Populate the catalog:
./target/release/media-scanner --once          # single pass, then exits
./target/release/media-scanner                 # or run as the daemon

# 3. Start the server (defaults: port 8200, auto-detected LAN IP):
./target/release/media-server
```

Both read TOML configs (`--config <path>`, defaults to the file in the working
directory). The database defaults to `~/Library/Application Support/mediaserver/media.db`
on the **internal disk** — keep it off external/network volumes; SQLite WAL's
multi-process locking is only reliable on a local filesystem. The scanner opens the
database read-write and runs migrations; the server opens it read-only.

`ffprobe` (from `brew install ffmpeg`) supplies video duration/resolution/codecs. Without
it, videos are still catalogued from their names — just without technical attributes.

## What clients see

```
Movies    → All Movies / Recently Added / 4K / By Year / By Decade / By Genre /
            By Director / By Franchise / By Rating / Folders
Music     → Recently Added / Artists / Albums / Genres / Folders
TV Shows  → Recently Added / 4K / Series → Season → Episodes, plus Folders
```

Metadata is local-only: filename parsing (`Heat (1995).mkv`, `Show S01E02 Title.mkv`),
embedded tags (ID3/Vorbis/FLAC/MP4 via lofty), and Kodi-style `.nfo` sidecars
(`<movie><title><year><genre><director>`, `<episodedetails>`), which override
name-parsed values.

**Search** is in the bar across the top of every page and scoped to the container you are
in *and everything below it* — search within a genre, a series, a decade, or from the
home page for the whole library; the box says which, and the results of a narrower search
link to the same words over everything. Terms are matched case-insensitively (all terms must
match) against title, series, artist, album, genre, director, and year, and results
can be taken as a playlist. The same engine backs UPnP **ContentDirectory Search**,
so capable clients (BubbleUPnP, many TVs) can search the server directly:
`SearchCriteria` clauses with `contains` become terms, an `upnp:class` constraint keeps
that class and those derived from it (films are `object.item.videoItem.movie`, episodes
plain `object.item.videoItem`), and `*` matches everything. An answer holds 500 items at
most; `TotalMatches` is the real count and `StartingIndex` pages to the end, by title. No
other order is offered: `GetSortCapabilities` is empty and `SortCriteria` is ignored.

**Recently Added** lists the newest catalogued items per type (`recent_count` in
`media-server.toml`, default 25), by the time the file entered the catalog — not its
mtime, and untouched by later re-extraction. TV and music entries are fully qualified
("The Wire S01E03 - The Buys", "Artist - Album - Track") since a bare title means
little out of context.

**Directory-level music overrides**: tagless audio (courseware, audiobooks,
rips) falls back to path guessing, which can shred one collection into many junk
"artists". Drop a `music.toml` anywhere in a music root:

```toml
artist = "Headspace"
# album_artist = "..."   # optional
# album = "..."          # optional — omit to keep per-folder albums
# genre = "Meditation"   # optional
# track_number_prefix = false   # leading digits are part of the title
#                               # ("30 Minutes"), not track numbers
```

Set fields apply to **every track beneath that directory**, overriding tags and
path fallback; absent fields resolve as usual. Files **inherit field-wise**: each
field takes the nearest ancestor that sets it, so a top-level music.toml can declare
the artist and parsing rules once while deeper files override only the album. Edits
are picked up live by the watcher, or at the next reconcile.

**Multiple qualities of the same item** (same movie title + year, or the same
episode number) are merged into a single entry carrying one `<res>` per file,
best-first — naive clients that only read the first `<res>` stream the best copy,
capable ones offer the choice. The Folders view always mirrors the actual files.

The detail page of a video also says which **captions** it has: "web" ones (a
same-name `.srt` sidecar, what the pages serve), embedded tracks — text, or
bitmap (PGS/VobSub), which players such as VLC show but the web player cannot —
both, or none.

**Cover art** is served at `/art/{id}` and advertised per item (and per music album
container) via `upnp:albumArtURI`, so capable clients show posters and album covers.
Sources, in order: a `<stem>-poster.jpg/png` sidecar (movies/TV — what media-enrich
downloads), a directory-level `cover.jpg`/`folder.jpg`/`front.jpg` (music), or a
picture embedded in the audio tags. Adding or changing artwork is picked up by the
watcher immediately, or by the next reconcile pass.

**Folders that only sort things** (By Genre, 1990s, a director, a franchise, a music genre,
the sections themselves) have no art of their own, so the server draws it: up to three posters or album
covers from the folder, fanned over a blur of the front one, with the folder's name below. A
folder with no pictures in it gets its name on a plain colour. Each also gets a description,
such as "95 films, 1941–2026, including The Godfather and Se7en".

- The posters are the best rated dozen's, three at a time, and change every Monday. No
  film is on two pictures of one listing unless a folder has no other. Recently Added shows
  the newest.
- Pictures are drawn when first asked for, two at a time, and kept in `folder-art` beside the
  catalog for 30 days. Each address changes with its picture, so clients that cache by
  address never show an old one, and a new week counts as a change of the library.
- **Your own image** goes first: put a JPEG or PNG named as the folder is into the `artwork`
  directory beside the catalog (or `artwork_dir` in `media-server.toml`). `Crime.jpg` is for
  every folder called Crime; `Movies/Crime.jpg`, `TV Shows/4K.jpg` or `Music/Rock.jpg` for
  that section's only. Case doesn't matter, and a character file names can't have is a `-`.
  It shows the next time a client lists the folder.
- A **director** has their portrait in front of their films, once media-enrich has fetched
  it (see below); one TMDB has no photo of has the films alone.
- Series, seasons and albums keep the art they have. In the Folders views a
  directory with one film or series in it has that one's poster, and one with no pictures
  stays plain; the web pages list directories as text.

### Enriching genres with media-enrich

Libraries without `.nfo` files or embedded tags have no local source for genres. The
`media-enrich` tool fills that gap while keeping the scanner itself fully offline: it
looks movies up on TMDB (from the filename's title/year) and writes standard Kodi
`.nfo` sidecars plus `<stem>-poster.jpg` images, which the scanner then picks up like
any other local metadata. TV roots are enriched too: episodes are grouped by parsed
series, matched via TMDB's TV endpoints (one call per season), and get per-episode
`.nfo` files (canonical show name + real episode titles) and a `poster.jpg` in each
series folder.

```sh
export TMDB_API_KEY=...                        # free key: themoviedb.org/settings/api
./target/release/media-enrich --dry-run        # show the plan, no network/writes
./target/release/media-enrich                  # enrich files missing an .nfo
./target/release/media-enrich --refresh        # also re-fetch previously generated .nfo
```

Movie `.nfo` files also get the **real IMDb rating**: enrichment resolves each match's
IMDb id via TMDB, then joins against IMDb's official non-commercial ratings dataset
(`title.ratings.tsv.gz`, ~7 MB, cached beside the database and refreshed weekly, or per
`--ratings-max-age-days`). No scraping, no extra API keys, license-clean for personal
use. The server's "By Rating" view buckets movies (9+, 8–9, …, Unrated), best first,
with the score prefixed to the title. `--no-ratings` opts out.

Movie and series sidecars also get the tagline, the age certificate (`<mpaa>`), up to three
studios or networks, and the cast: a film's first ten by billing, a series' ten in the most
episodes. Certificates are the United States' unless `certificate_country` in `[enrich]`
names another country; changing it later takes a `--refresh`. Nothing is made up from
another country's: a film never rated in yours has none. Sidecars written by hand or by
other tools are read for the same elements.

**Directors' portraits** are fetched from TMDB as well, for the server to put on their
folders, into `portraits` beside the catalog (`Ang Lee.jpg`). Whose photo it is comes from the
credits of a film of theirs, never from a search for the name. Films enriched in the same run
bring their directors along; for the rest it takes one call for each film with a director
still missing, and the photo itself. An empty `NAME.none` says TMDB has none, and is asked
about again after 90 days. Clients learn of new portraits by themselves. `--no-posters` skips
them, as does having no TMDB key; `--refresh` fetches them all again, and a picture of your
own in `artwork` goes first.

**Automatic enrichment**: with an `[enrich]` section in `media-scanner.toml`, the
scanner daemon runs media-enrich itself whenever new media is catalogued — debounced
(one run per burst of files), serialized (one run in flight), rate-limited, and
triggered only by new media files, never by the sidecars enrichment writes (which
would loop). New files therefore appear in clients within seconds with parsed
metadata, then upgrade themselves with genres, directors, ratings, and artwork about
a minute later. Export `TMDB_API_KEY` in the daemon's environment. With `--once`,
enrichment runs synchronously followed by a second reconcile.

It is safe to re-run any time (e.g. after adding movies): files that already have an
`.nfo` are skipped by default. The exception is a sidecar this tool wrote before it knew of
some field (the cast, say): the next run, automatic or not, fetches that film or series
again and rewrites the sidecar in place. If TMDB stops answering on the way, what was
fetched is written and the run after that does the rest. `--refresh` re-fetches only sidecars carrying the
tool's "generated by media-enrich" marker; hand-written `.nfo` files are never touched
unless you add `--force`. It reads the scanner's config (`--config`) to find the movie
roots. Sidecar changes are noticed by the running scanner immediately (watch events),
or at the next reconcile pass otherwise — the catalog tracks each sidecar's mtime.

**Identity is by TMDB id once known.** A sidecar carrying
`<uniqueid type="tmdb">ID</uniqueid>` (every generated one does) is refreshed by that
id — never re-searched — so a match cannot drift between runs. A `tvshow.nfo` is refreshed
by its TMDB id or, lacking one, its IMDb id. A filename's year is
never dropped from the search either: `The.Mummy.2026.mp4` with no 2026 hit is reported
as unmatched rather than becoming *The Mummy* (1999).

**Correcting a misidentified movie**: find the right entry on themoviedb.org (the id is
in its URL, e.g. `…/movie/1304313-lee-cronin-s-the-mummy`), delete the wrong
`<stem>-poster.jpg`, and save a one-line pin as `<stem>.nfo`:

```xml
<movie><uniqueid type="tmdb">1304313</uniqueid></movie>
```

The next run (automatic, or `media-enrich`) fetches that film by id and replaces the
pin with a full sidecar and poster. A hand-written `.nfo` that has a `<title>` is not
a pin: it is yours and stays as written (its tmdb id is still honoured under
`--refresh --force`).

Test with VLC (View → Playlist → Universal Plug'n'Play) or BubbleUPnP. The server
announces itself over SSDP (every `ssdp_alive_secs`, default 120s, each announcement
sent twice — multicast is lossy, wifi especially) and sends `ssdp:byebye` on shutdown.

### What a UPnP client is told about an item

Beyond the usual title, class, genre, director, artwork, size, duration and
resolution, the DIDL-Lite carries what the sidecars and tags say of an item, for a client
to show, and what another system needs to catalogue it or judge whether it can play it,
without opening the file:

| Where | What | Example |
|---|---|---|
| `<dc:description>` | films, episodes, series and seasons: the IMDb rating, the tagline, then the plot | `IMDb 8.3/10 · A Los Angeles crime saga. · Obsessive master thief…` |
| `<dc:description>` on a folder that sorts things | what is in it | `95 films, 1941–2026, including The Godfather and Se7en` |
| `<upnp:longDescription>`, `<xbmc:rating>` | the plot alone and the rating alone, where Kodi reads them | `8.3` |
| `<dc:date>` | an episode's air date or a series' premiere; for the rest the year, as its first day | `2001-03-04`, `1995-01-01` |
| `<upnp:genre>` | of a film, a track, a series; an episode has its series' | `Crime, Drama` |
| `<upnp:rating>` | the age certificate of a film or a series; an episode has its series' | `R`, `TV-MA` |
| `<dc:publisher>` | up to three, one element each: a film's studios, or the networks of a series (also on its episodes) | `HBO` |
| `<upnp:actor role="…">` | up to ten, one element each: a film's leads, or a series' regulars (also on its episodes) | `Al Pacino` |
| `<upnp:programTitle>` | an episode's title without the number `<dc:title>` puts before it | `Pilot` |
| `<upnp:seriesTitle>`, `<upnp:episodeSeason>`, `<upnp:episodeNumber>` | where an episode belongs; season 0 is Specials. A season container has the first two, a series container the first | `The Sopranos`, `2`, `1` |
| `<upnp:artist>`, `<upnp:artist role="AlbumArtist">` | a track's artist, and its album's when tagged; album containers have the one they are filed under | `Nina Simone` |
| `<dc:language>` | audio languages of the best rendition, one element each (BCP 47) | `en` |
| `<xbmc:uniqueidentifier>` | IMDb id: a movie's, an episode's own, or on a series container the series' | `tt0113277` |
| `res@sampleFrequency`, `@nrAudioChannels`, `@bitsPerSample` | first audio track; bits for lossless only | `48000`, `6`, `24` |
| `res@rms:videoCodec`, `@rms:audioCodec` | ffprobe's codec names; audio is the first track's | `hevc`, `eac3` |
| `res@rms:videoBitDepth` | bits per component | `10` |
| `res@rms:dynamicRange` | `sdr`, `hdr10`, `hlg`, `dolby-vision`, or `dolby-vision,` plus the format its base layer falls back to | `dolby-vision,hdr10` |
| `res@rms:audioLanguages` | this file's audio languages, comma-separated in track order | `en,fr` |

The IMDb rating leads the description because that is the field clients generally show, and
no standard property holds a score: `upnp:rating` is the age certificate. All of this but
the music comes from the `.nfo` sidecars, so a film without one has no description ([media-enrich](#enriching-genres-with-media-enrich) writes them). Some
players, VLC among them, never show a description whatever the server sends.

Namespaces: `xbmc` is `urn:schemas-xbmc-org:metadata-1-0/` (Kodi's, which reads the id
back), `rms` is `urn:schemas-rust-mediaserver:metadata-1-0/`. The stream attributes sit
on `<res>` because an item with several renditions has one `<res>` per file, each with
its own. Anything unknown is left out rather than guessed: a missing `dynamicRange`
means not probed, `sdr` means probed. Commentary tracks don't count towards the
languages, subtitles aren't listed, and HDR10+ reports as `hdr10` (telling them apart
takes decoding frames).

### When discovery misbehaves

UPnP's weakness is that multicast discovery is the only standard entrance, and
routers/APs mistreat multicast in creative ways. Two escape hatches:

- **Unicast announcements**: list stubborn devices in `ssdp_unicast_clients` and every
  announcement is also delivered straight to them — no multicast involved. Works for
  clients that are dropping packets; a device whose SSDP stack is fully wedged (some
  Apple TVs until rebooted) needs the second hatch.
- **A relay beacon on another segment**: run `media-announcer` on an always-on box
  in that network — see "Remote announcers" below.
- **Playlists, no discovery at all**: `/playlist.m3u` (or `/playlist/movies.m3u`,
  `/playlist/tv.m3u`, `/playlist/music.m3u`) exposes the whole catalog with proper
  display titles to anything that can open a URL — VLC's "Open Network Stream", a
  browser, a car head unit. Same streaming endpoints as UPnP, zero SSDP. Every
  container of the virtual tree — a genre, a decade, a rating bucket, a series or
  season, an artist or album — has a playlist too (`/playlist/id/<objectid>.m3u`,
  recursive with per-file dedup, so a series playlist spans its seasons), and a
  search has one at `/playlist/search?mq=<terms>`; the web pages no longer link
  these, since the in-browser player covers playback. The full virtual tree is
  browsable as HTML at `http://<server>:8200/` (also `/browse`). Every container
  link shows how many playable items live beneath it, and listing rows carry a 4K
  chip and the IMDb rating as a colour-coded box. Every item links to a **detail
  page** (`/item/<id>`) showing the poster, plot, IMDb rating, genres, director,
  duration, resolution and frame rate ("1920 × 1080 @ 23.976 fps"), codecs,
  container, file size, and when it was added.
  Series and season pages are decorated too: the poster (promoted from an
  episode's artwork), the description from a Kodi-style `tvshow.nfo` /
  `season.nfo` (series pages add the IMDb rating and a link to the IMDb entry),
  and — on a series page — a season × episode **ratings grid**, every cell a
  colour-coded rating box linking to that episode.
  **Air dates**: an episode's `<aired>` shows on its detail page and card, and
  series and seasons carry their year in the listing — "Curb Your Enthusiasm
  (2000)" from `tvshow.nfo`'s `<premiered>` (else the earliest episode on hand),
  "Season 2 (2001)" from its earliest episode. media-enrich writes both tags from
  TMDB; sidecars that predate them are upgraded in place on its next run.

### Remote announcers (media-announcer)

Discovery and serving are deliberately bifurcated: the **server** announces only on
the interfaces it should actually serve from (`ssdp_addrs`), while **announcers** —
small relay daemons on always-on hosts in other network segments — carry discovery
where the server's own multicast doesn't reach reliably.

The motivating topology: the server wired on one network (its `advertise_ip`, the
canonical address every URL carries), with clients on an inner NAT'd network that can
reach it through their router. Rather than giving the server a (tenuous) wifi leg
onto the inner network, an announcer on any wired inner-network box relays discovery.
Note that a server interface on a client network is not just a discovery matter:
a directly-connected route makes *reply traffic* (the actual media) egress via that
interface — so "serve only over the wired link" means the server host should have no
address on the client network at all, with announcers covering discovery there.

`media-announcer` reads the same `media-server.toml` (`advertise_ip` required):

```sh
media-announcer --config media-server.toml    # optional: --interval-secs 120
```

Each interval it health-checks the server by fetching `device.xml` — which also
supplies the device UUID, so announcements always carry the server's true identity —
and while healthy it multicasts the standard alive set on the local networks and
answers M-SEARCH queries (so clients opening their UPnP view get an instant local
response). If the server disappears it sends one `byebye` and falls silent until the
server returns; it can never advertise a dead server. Multiple announcers are
harmless — clients deduplicate by device UUID.

On networks the server isn't on, the announced `LOCATION` is the announcer's own
address: it serves a copy of `device.xml` on TCP port 8201 (`--relay-port`), whose URLs
all point at the server. Some clients silently discard a device whose `LOCATION` is not
on the subnet they heard it from — anything built on the ohNet library does, which
includes **Infuse** — so relaying the server's address as is left it invisible to them.
Only that one document comes from the announcer; browsing and streaming go straight to
the server. If a firewall on the announcer's host blocks the port, no client on that
network will find the server. (The server's own announcements always carry
`advertise_ip`, on every interface, so a second network is a job for an announcer.)

Deployment: `deploy/media-announcer.service` for Linux (systemd). On macOS, run it
as a **root LaunchDaemon** (`/Library/LaunchDaemons/`) with the binary and config
copied to the internal disk (e.g. `/usr/local/bin`, `/etc/mediaserver/`): user-session
LaunchAgents are blocked by macOS Local Network privacy (multicast fails with a
misleading "No route to host"), system processes cannot read external volumes, and
the binary should be ad-hoc signed with a stable identifier
(`codesign -s - -i com.mediaserver.announcer --force <binary>`) — re-sign after
rebuilds. The announcer needs no privileges, no state, and no database — just the
config and the network.

On Windows the installer below sets it up (`-Relay`).

### Windows

The whole server runs on Windows 10 or later (64-bit), for media on that machine's own
drives. Build it on the Mac with `deploy/build-windows.sh`, which puts the programs and
their installer in `target/windows/`; copy that folder to the Windows box. It needs ffmpeg,
and offers to install it with winget if it isn't there. In a PowerShell window opened as
administrator, in that folder:

```powershell
Set-ExecutionPolicy -Scope Process Bypass -Force
.\install-windows.ps1 -Movies 'D:\Movies' -Tv 'D:\TV Shows' -Music 'E:\Music' -Relay 192.168.0.10
```

Name only the kinds there are; several folders go `'D:\Movies','E:\Films'`. `-Relay` is
optional: the address of a media server on *another* machine for the announcer to relay
here, and on its own it installs just the announcer. `-Name` sets what players call this
server. The installer asks for a TMDB key, opens the ports in Windows Firewall to private
addresses only, and starts everything as scheduled tasks that run from boot with nobody
signed in: scanner and server as an ordinary user under the installing account (so no
network shares), the announcer as Local Service.

| | |
|---|---|
| Programs and settings | `C:\Program Files\MediaServer` (`scanner.toml`, `server.toml`, `announcer.toml`) |
| Catalog, watch history, logs | `C:\ProgramData\MediaServer` |
| Update, or apply changed settings | copy the new folder over and run it again with no arguments, as the account that installed it |
| Change what may be done to the videos | run it with `-Configure` |
| Remove | `-Uninstall`; the catalog and watch history stay |

It asks about each thing that reads or changes the videos at length (saving subtitles,
finding intros, clearing titles, embedding subtitles, converting `.mkv`, raising quiet
soundtracks), with what it costs in time and space. Enter at every question changes nothing
in the videos; `-NoQuestions` answers that way unattended. `-Configure` asks again on a
server that is set up, keeps whatever else is in `scanner.toml`, and starts on the videos
already there without waiting for new ones. The rest of the settings are in
`media-scanner.example.toml`.

An update leaves the settings, catalog and watch history as they are. Everything is built and
copied over before the server stops, so it is away for seconds, and if the new programs can't
take the old ones' place the old ones are started again. Enrichment then runs once without
waiting for new media, for whatever the new version looks up that the old one didn't.

It is a server of its own, with its own library, profiles and watch history. A PC that sleeps
serves nothing until it wakes.

**Without a Mac, from a clone.** The installer builds the programs itself when they aren't
beside it. That takes Git, Rust and ffmpeg:

1. `winget install Git.Git`, unless the PC already has it. ffmpeg needs nothing here: the
   installer looks for `ffmpeg.exe` and `ffprobe.exe` on the PATH and offers to install them
   if they are missing. If they are somewhere else, name their folder with
   `-Ffmpeg 'C:\ffmpeg\bin'`.
2. Rust from <https://rustup.rs>. Accept the Visual Studio parts it offers: they hold the
   linker and the C compiler.
3. In a new PowerShell window opened as administrator:

```powershell
git clone https://github.com/dwforbes/media_server.git
cd media_server
Set-ExecutionPolicy -Scope Process Bypass -Force
.\deploy\install-windows.ps1 -Movies 'D:\Movies' -Tv 'D:\TV Shows'
```

To update, in a PowerShell window opened as administrator, in the clone:

```powershell
git pull
Set-ExecutionPolicy -Scope Process Bypass -Force
.\deploy\install-windows.ps1
```

Where Windows' Smart App Control is on, it can block Rust and these programs, since none of them
are signed.

## How the pieces cooperate

- SQLite runs in WAL mode: the scanner is the only writer, the server only reads.
- Files enter the catalog as `pending` and only become `ready` in the same transaction
  that writes their attributes — the server never surfaces half-scanned files. A file
  the watcher reports is held until its size and mtime have stayed put for
  `settle_secs` (30 s by default: multi-GB network copies stall for seconds at a
  time, and the watcher's debouncer emits events throughout a copy rather than
  waiting for it to end). If ffprobe still can't read it then — an MP4's moov atom
  is written last — it is retried a few times with a growing delay before being
  catalogued as-is. The reconcile pass skips files modified within the same window.
- The server polls `PRAGMA data_version` (2 s); any scanner commit bumps the
  ContentDirectory `SystemUpdateID`, so browsing clients refresh on their next poll —
  and clients that subscribed to events (GENA: `SUBSCRIBE` at `/event/cds` with a
  callback URL) are told at once, by an HTTP `NOTIFY` carrying the new id. Leases run
  up to 30 minutes and are renewed by the client; callbacks are accepted only on
  private, link-local or loopback addresses, and a subscriber that stops answering is
  simply dropped when its lease lapses. Whether a stale listing actually refreshes is
  then up to the client: some re-browse on the event, some only compare the id on
  their next Browse, and some ignore both.
- Every node in the UPnP tree has a stable, parseable object id (`mv:year:1995`,
  `mu:album:<b64>:<b64>`, `dir:<root>:<b64 path>`, `it:<file id>`) that maps directly to
  a query — no in-memory tree to invalidate.

### media-title: fixing embedded container junk

Some releases embed the scene filename as the container title, which players like
VLC prefer over the server-supplied name once playback starts. `media-title`
inspects and neutralizes that in place — a header-only patch, no re-muxing: MP4
title atoms are renamed to `free` (the standard padding atom); MKV/WebM Title
elements are rewritten as Void. Format is detected by magic bytes, not extension.

It also removes **embedded subtitle tracks** from MP4s the same way (the subtitle
`trak` box is renamed to `free`), which is how you undo a wrongly-matched `.srt`
that got embedded by enrichment: strip it, fix the sidecar, and the next enrich run
embeds the corrected one. Matroska subtitle removal would orphan cluster data, so
there it prints the `ffmpeg` remux command instead of guessing.

```sh
media-title file.mp4 episode.mkv     # show embedded titles and subtitle tracks
media-title --strip *.mp4 *.mkv      # neutralize titles (titleless files untouched)
media-title --strip-subs file.mp4    # remove embedded subtitle tracks

# audit a whole library:
find /mnt/media -type f \( -iname "*.mp4" -o -iname "*.mkv" \) -print0 \
  | xargs -0 media-title | grep ': title '
```

The running scanner re-extracts touched files automatically (a harmless no-op).

The detail and player pages name what you are watching — an episode shows
"Series — Season N, Episode M" beside its title, with the series and season linked to
their browse pages, a track shows artist and album linked likewise (so anything found
via search is one click from its siblings), and the detail page carries
"« Prior episode" / "Next episode »" links (songs likewise) that step through the
whole series (or album) in order, the last episode of a season continuing into the
next season that exists — and
hovering (or tab-focusing) the "details" link beside the player's title reveals a
card with the poster, plot, IMDb rating (linked to the IMDb entry when known),
genres, director, duration, resolution, codec, size and the same
"« Prior episode" / "Next episode »" links, so you rarely
need to navigate back for context. The in-browser player (`/play/{id}`, linked from
every video detail page) skips 10 seconds on ← / → and toggles play/pause on space —
wherever focus is, not only with the video focused; text fields and focused buttons
keep the keys — offers a "Skip intro" /
"Skip credits" button when the catalog knows the segments (see "Skip intro /
skip credits" below), and stamps the
playback position into the URL fragment once a second while playing (and on pause or
scrub) — `…/play/596#128s` — so the address bar is always a resumable, shareable link; opening such a URL seeks
there once metadata loads and notes "Resuming at m:ss — start from the beginning"
beside the skip hint for 30 seconds. Fragments are
never sent to the server, so this is purely client side and nothing is stored
server-side. The position is also stashed in the browser's sessionStorage per file,
covering the return trip the fragment cannot: leaving through links and coming back to
the program some way other than Back. In that case a "resume at m:ss" link appears
beside the skip hint for 30 seconds — while it shows, the stored position is protected
from being overwritten by the fresh playback, and clicking it jumps there; unclicked,
it removes itself and normal position tracking resumes. Finishing a program clears its
stored position, and sessionStorage means it is per-tab and gone when the browser
closes.

Episodes and album tracks auto-play into the next one when they end ("Auto-play next
episode", a checkbox under the player, remembered per browser; a "Next up" link sits
beside it). Rather than navigating — which would drop a fullscreen player — the page
fetches the next episode's page and swaps its pieces into place: source, poster,
subtitle track, heading, hover card, next-up note and CC button, with the URL updated
via `pushState` so reload, bookmark and resume keep working. The `<video>` element
itself never changes, so fullscreen survives the hand-over. Music plays on the detail
page itself — an `<audio>` player sits under the title, and the same in-place
hand-over steps through the album — and with a player on the page the "Prior" /
"Next" / "Next up" links swap the neighbour in the same way instead of reloading.

A **CC** button at the right border of the skip-hint line under the video — the line
whose centre carries the resume notes — (present whenever the program has captions: an
`.srt` sidecar or an embedded text track) opens a captions panel down
the right side of the page, the video narrowing to make room; on phones it sits below
the controls instead. Every line of the subtitle track is listed with its time, but
placed along the program's running time rather than simply stacked: each line sits at
its start time on a pixels-per-second scale and is pushed down only as far as the line
above it needs, so a silent stretch is blank space and a fast exchange packs solid —
the column is the program's timeline, with a rule running on through the gaps. The
scale is the program's own (the median of line height over seconds to the next line,
so a typical pair of lines just touches). A bar marks the current position, drifting
through the silent stretches; the current line is highlighted; the list follows
playback unless you have scrolled it yourself — then it holds for twenty seconds, and
while now is out of view an arrow with the current time sits over the list's top or
bottom edge, pulsing slowly at first and quickening as the jump back approaches (a click
on it goes at once); and
clicking a line seeks there and plays (a modifier-click opens the same `#position`
resume link in a new tab). The lines come from the WebVTT track the browser already
loaded for the `<track>` element — the same conversion the on-video captions use,
embedded tracks included once their extraction finishes — so nothing is fetched twice
and no parsing happens in the page. The panel is remembered per browser like
auto-play: it re-opens on the next program with captions and follows in-place episode
swaps, hiding itself for a program that has none.

**Speakers.** A same-name `.rttm` sidecar beside the video — a speaker diarization in
the NIST Rich Transcription Time Marked format every diarizer (pyannote, NeMo,
sherpa-onnx) writes, one `SPEAKER <file> 1 <start> <duration> <NA> <NA> <label> <conf>
<NA>` line per stretch of speech — names who is talking. The ninth field is the
diarizer's confidence in the label, 0–1, where it gives one (`<NA>` otherwise, as
pyannote writes it): a segment scored below 0.9 is ignored — a guess the diarizer
itself doubts is worse than no label — and an unscored one is kept. The server joins it to the
captions at request time: each cue takes the label whose speech overlaps it the most,
written into the WebVTT as a voice span (`<v Label>…</v>`, the one caption construct
browsers carry a speaker in), and a cue whose lines each open with a dash — two people
in one cue — is split by line, each labelled from its own share of the cue's time. The
panel and the pop-out window show the label before each line in a colour of its own
(handed out in order of first appearance, so the leads get the clearest hues) with a
bar of that colour along the timeline, and a dashed exchange becomes a line per
speaker. A two-silhouettes button in the panel's header (in the pop-out window too)
turns the speakers off and on — names and colours go, the lines stay — and the choice
is remembered per browser; while the program has no speaker data the button sits
faded and struck through. The sidecar is time-based, not cue-based, so it stays valid when the `.srt`
beside it is corrected; it is read on every load, so one that arrives or changes shows
on the next play. Nothing catalogs it, and nothing here produces one: a diarization is
a GPU job for another machine, whose contract with this server is the `.rttm` it
writes and the audio it fetches (next).

### Audio for analysis off this host

A diarizer or caption aligner on another machine wants the dialogue as a few dozen
megabytes of speech-rate audio, not the multi-gigabyte file it sits in — and demuxing
over SMB reads most of the file anyway, since audio packets are interleaved between
video ones. So the server offers the track itself:

```
GET /api/captions                 every video: id, root, path, duration_ms, srt, rttm, audio
GET /audio/{id}.flac              mono 16 kHz FLAC of the dialogue track
GET /audio/{id}.flac?channel=center   the front-centre channel alone (5.1 and wider)
GET /audio/{id}.flac?rate=22050   another sample rate, 8000–48000
```

The listing carries each video's root path as this host mounts it and the path
beneath, which together name the file, so a worker that has the share mounted can
write its `.rttm` (or a corrected `.srt`) beside the video; `srt` and `rttm` say
which sidecars are already there. The audio is ffmpeg decoding, downmixing and
resampling straight into the response — nothing is cached, the FLAC carries no
duration (it is a pipe), and a client that disconnects takes its ffmpeg with it. The
stream is the one flagged default, else the widest, the same choice ffmpeg makes
alone. `channel=center` takes the front-centre channel where a surround mix keeps its
dialogue, which diarizes cleaner than a downmix that folds the score back in; a stereo
or mono source folds down regardless. Each stream holds one of the two shared ffmpeg
permits for as long as it runs, so a worker fetching in parallel queues rather than
forking a process apiece. A file ffmpeg cannot read answers 502 with its complaint; one
with no audio stream, 404.

The panel can also leave the page: the ⧉ button in its header pops the captions out
into a browser window of their own (`/captions/{id}`), the page gets its full width
back, and the window can be dragged to another monitor and resized. The two stay in
step over a same-origin BroadcastChannel keyed by a per-tab session — the player
broadcasts its position and program, the window highlights, scrolls and, when auto-play
moves to the next episode, loads that episode's captions; clicking a line in the window
seeks the player. "dock" brings the panel back into the page. The captions are in one
place at a time: the CC button stays lit while they are in the window (outlined rather
than filled) and a click on it closes the window; closing the window any other way
unlights the button; a player page that reloads, or moves to another program in the
same tab, finds its window again; and leaving the player — closing its tab or
navigating elsewhere — closes the window too, after a few seconds' grace so that a
reload does not. It is an ordinary window, not always-on-top (browsers
don't allow that), so it lives best on a second monitor; touch devices, which have no
floating windows, don't show the button.

The same stripping runs automatically as part of enrichment when `strip_titles = true`
is set in the scanner config's `[enrich]` section (or with `media-enrich
--strip-titles`), so newly added releases are cleaned without a manual step. It is
opt-in because it is the one step that writes into media files rather than beside them.

### HEVC on Apple devices: hev1 vs hvc1

Safari, QuickTime and iOS decode HEVC in MP4 only from `hvc1` sample entries — the
variant whose parameter sets live in the header's `hvcC` box. `hev1`, which permits
in-band parameter sets, is refused outright, whatever the stream actually holds; VLC,
Windows and ffmpeg play both, which is why the failure looks random until you probe:
`ffprobe` prints the tag beside the codec (`hevc (Main 10) (hev1 / …)`). ffmpeg's
default for HEVC in MP4 is `hev1`, and most x265 MP4 rips carry it. Since `hvcC` nearly
always carries the parameter sets anyway, `hev1` is `hvc1` in all but name — and the
name is four bytes in the header. So:

- `media-title file.mp4` reports the tag; `media-title --hvc1 file.mp4` retags it in
  place, after checking that `hvcC` lists the VPS, SPS and PPS. A file whose header
  lacks them (rare) is reported as needing a remux: `ffmpeg -i in.mp4 -c copy -tag:v
  hvc1 out.mp4`.
- Enrichment does the same for every video under the movie and TV roots on each run
  (`fix_hevc_tags = true` by default; `--no-fix-hevc-tags` or `fix_hevc_tags = false`
  to leave files alone), reporting what it retagged and what needs a remux; the dry run
  lists what it would do. The MKV remux and the subtitle embed steps write `hvc1`
  themselves, so nothing they produce needs it.

### Frame timing: HEVC without composition offsets

Some x265 releases arrive with B-frames but no `ctts` box in the video track, so
every frame's presentation time equals its decode time. VLC and ffmpeg re-sort frames
by picture order count and never notice; browsers hand the decoder display-order
timestamps in decode order and drop whatever comes out late — about a sixth of the
frames, seen as judder — while the same file is flawless in VLC. The tell is
`ffprobe -select_streams v:0 -read_intervals %+#8 -show_entries packet=dts_time,pts_time`
showing every pair equal on a file whose stream reorders.

With `fix_frame_timing = true` in `[enrich]` (or `media-enrich --fix-frame-timing`),
enrichment checks every `.mp4` on each run — a header read, plus one `ffprobe` for an
HEVC track without `ctts` to see whether it reorders at all — and repairs the
defective ones **losslessly**: the picture order counts are read from the slice headers
(ffmpeg's `trace_headers` bitstream filter: a parse, no decode), the display order
derived per coded video sequence, a `ctts` box inserted into the sample table, and the
edit list and durations set to match (a sample carrying no picture — parameter sets or
an end-of-sequence marker on their own — is left where it is). Not a byte of the
streams changes, but the moov
grows, so the file is rewritten beside itself, verified (size, offsets in effect,
duration) and renamed over the original with its mtime kept. Opt-in, since it
replaces files; one file by hand: `media-enrich --timing-path "/mnt/media/Movies/Older/
Film.mp4"` (a file or a folder), with `--dry-run` to list what would change. H.264
files with the same defect are rare and not handled.

### The web pages, and art caching

The pages are server-rendered from the same tree UPnP clients browse, at the same ids
(`/browse/mv:genre:7`), but show it as a browser can: a bar with a tab per kind of library
(Films, Series, Music), search and who is watching; dark or light as the system is.

- **Home**: a recent film the viewer hasn't seen across the top (the best rated of the
  newest dozen), then rows that scroll sideways — Continue watching, recently added films,
  new episodes (a tile per series), series, top rated, 4K. Without a profile the picker
  comes first.
- **Films** (`/browse/mv`) is every film as a wall of posters, with pills for recently
  added, 4K, each genre and, with a profile, "Not seen" — which adds `?unseen=1` and stays
  on while moving between the pills. Year, decade, director, franchise, rating and folders
  are beside the heading. Any other list of films (a year, a director, search results) is a
  wall too; a film without a poster keeps its place with its name. Years, decades, directors,
  franchises and ratings are walls of the pictures the server draws for them (see Cover art). Folder
  views list files a line each, as they are on disk.
- **Series** is posters again, and a series or season opens on a banner with its plot and a
  Play button that knows where the viewer is ("Resume S02E03", or the next unseen one).
  Episodes are rows; the season × episode ratings grid is at the foot of the series.
- **A film or episode** opens on a banner — rating, year, running time, genres, director,
  plot, Play, Seen, the direct stream, IMDb — with the rest of a film's franchise below.
  What the file is (codecs, bitrates, captions, path) is folded under "File details".

Images load lazily, so a long wall costs nothing until scrolled to. Resting the pointer on
a poster or a row for half a second (or tabbing to it) opens a details card beside it —
plot, IMDb rating, genre, director, duration, resolution, codec, size — fetched from
`/card/{id}` the first time and kept. It floats over the page, always inside the window,
and goes when the page scrolls. Touch screens have no hover: a tap opens the item.

The stylesheet is `crates/media-server/src/ui.css`, compiled in and inlined into every
page; the shared parts are in `ui.rs`, the browsing pages in `browse.rs`.

Art is served to be cached: every `/art/{id}` response carries an `ETag` and
`Last-Modified` from the art file, a day of `max-age` (a week of
`stale-while-revalidate`), and answers a revalidation with a 304 rather than the bytes.
Where a page knows the item's extraction time it links the art as `/art/{id}?v=…`, which
is served `immutable` for a year — artwork changes re-extract the file and change the
version, so the URL changes with it and nothing stale is ever kept.

### Embedding sidecar subtitles

Some MP4 releases ship subtitles only as a same-name `.srt` beside the file, which
many UPnP clients can't use. With `embed_subtitles = true` in the `[enrich]` section
(or `media-enrich --embed-subtitles`), enrichment muxes that sidecar in as a
`mov_text` track — the equivalent of `ffmpeg -i in.mp4 -i in.srt -c copy -c:s mov_text`
— for MP4s that have **no** subtitle stream and exactly that one `.srt`. Existing
streams are copied, never re-encoded. It is the most invasive step (a whole-file
replacement), so it is conservative: mux to a temp file in the same directory, verify
the result with ffprobe (stream count, subtitle present, duration unchanged), then a
single atomic rename. Opt-in; needs `ffmpeg` on the PATH (`ffmpeg_path` otherwise).

The embedded track remembers where it came from. The file's `©too` ("encoding tool")
atom — the one atom meant to name the tool that wrote the file, which ffprobe reports
as `encoder` and `media-title` prints — records
`media-enrich; captions=srt:sha256:<hash of the embedded text>`. Every later run hashes
the sidecar and compares: replace or fix the `.srt`, and the next enrichment re-muxes
the file with the new track in place of the old one, under the same temp-file, verify,
rename discipline (`--dry-run` lists what would be replaced). A timestamp-only change
(a touch, a copy, a re-save in another encoding) is not a change. Captions are replaced
only when that record is present, the hashes differ and the file still has exactly that
one text track; captions of unknown provenance, or a file whose subtitle layout has
changed since, are left alone and mentioned in the output. Two consequences worth
knowing: deleting the sidecar of such a file lets the extraction step regenerate it
from the embedded track, whose text hashes differently, so the following run re-embeds
it once to re-anchor the record; and a plain `ffmpeg -c copy` of the file elsewhere
replaces the atom with ffmpeg's own name, after which the captions count as unknown
provenance. The remux step records the same thing when it embeds a sidecar.

None of this polls. The check runs inside an enrichment run, and a run is what the
scanner starts when new media settles — or, new with this feature, when an `.srt` is
written (after the same quiet period; sidecars a run itself writes, such as extracted
ones, do not re-trigger it). Within a run the embed step keeps a memory beside the
catalog, `enrich-captions.json`: for every video with a same-name `.srt`, the size and
mtime of both files at the last look and what was concluded. A pair whose stamps have
not moved is skipped without reading, hashing or probing anything, so a run over an
untouched library costs its directory walk and nothing more; a corrected sidecar, a
remux or a title strip moves a stamp and earns one fresh look. Dry runs read the memory
but never write it, and a file that fails is not recorded, so it is retried. A sidecar
the extraction step regenerates is recorded as it stands, so it is not re-embedded
merely for having been regenerated — only if you then change it.

**An existing library, and files embedded before records existed.** The first run
after this change looks at every pair once (the cost every run had before) and then
settles into the memory. A track with no record — embedded by an earlier version of
this tool, or by anything else — is not re-injected: when the file has exactly one text
track, the run reads that track and compares it with the sidecar cue by cue (timings
and words; indices, styling tags and line breaks do not count). If they match, the
sidecar is *adopted* as the track's source — remembered in the memory, the file
untouched — and from then on a corrected sidecar is embedded like any other; the run
reports these as "existing caption track matches the sidecar". If they differ, the
track is kept and the file is listed once as "they differ from the sidecar": either the
sidecar was corrected before this change existed, or the track came from somewhere
else. For a library where you know the sidecars are the truth, one manual
`media-enrich --config … --adopt-sidecar-captions` embeds those sidecars too; each file
gets the record and needs no further special treatment.

### Extracting embedded subtitles to sidecars

The reverse direction runs by default: for every video that has **no** same-name
`.srt`, enrichment extracts the best embedded text subtitle track to `{stem}.srt`
(`ffmpeg -map 0:s:N -f srt`), so VLC, Infuse, Kodi and UPnP renderers can all use it
and the web player has captions the moment playback starts. "Best" means full
captions over a **forced** track (foreign-language passages only — often listed
first and a poor default): English is preferred, SDH/CC (full dialogue plus sound
cues) over plain, forced tracks last, judged from the container's `forced` /
`hearing_impaired` flags and the track title. Bitmap tracks (PGS, VobSub) are not
text and are left alone, as is any `.srt` that already exists — hand-made sidecars
are never overwritten. Disable with `extract_subtitles = false` (or
`media-enrich --no-extract-subtitles`).

The web player falls back to extracting on demand — same track choice — into a
`vtt-cache` directory beside the catalog, for files enrichment has not reached yet
(or could not write beside). Concurrent viewers of the same file share one
extraction. The cache (and the detail page's note of what a file carries) is keyed
to the file's size and mtime together, since enrichment's rewrites keep the mtime
on purpose; a rewritten file is probed afresh.

### Skip intro / skip credits

The catalog stores **skippable segments** per video file (intro, credits, recap,
commercial break), and the web player overlays a "Skip intro" / "Skip credits"
button while playback is inside one — a nudge, never an auto-skip. Credits
usually run to the end of the file, so skipping them fires the normal
end-of-media path and auto-play-next carries straight into the next episode.
(Web player only; UPnP has no vocabulary for this.) Three sources feed the
segments, in order of authority:

- **Chapter markers**: chapters named like "Opening", "Intro", "End Credits",
  "Recap" / "Previously on" are recognized during extraction (conservatively —
  unnamed or ordinary chapters yield nothing).
- **`.edl` sidecars**: a Kodi-style edit decision list beside the file (what
  comskip emits) — one `start stop action` line per segment, seconds. Cut (0)
  and commercial-break (3) actions become segments; EDL carries no
  intro/credits notion, so the kind is inferred from position (reaching the
  file's tail = credits, starting in the first five minutes = intro, anything
  else a commercial break). The sidecar is deliberate, so its presence — even
  empty — silences the other two sources; like `.nfo` files it is tracked by
  mtime, and edits are picked up by the watcher or the next reconcile.
- **Automatic audio detection**: episodes of a season share nearly identical
  intro and credits audio, so the scanner decodes each episode's first ten and
  last five minutes (ffmpeg, mono 11 kHz), fingerprints them with chromaprint,
  and cross-matches episode pairs — candidate alignments by hash voting (intro
  and credits sit at different relative offsets between two episodes, so a
  single best alignment is not enough), then gap-bridged runs of near-identical
  items along each. Median consensus across pairings (two agreeing pairings,
  or one in a two-episode season) yields each episode's intro and credits,
  stored as source `audio` — never overwriting the deliberate sources above.

Detection is incremental: fingerprints are cached in the catalog keyed to the
file's size and mtime, so a newly arrived episode decodes only itself and is
matched against its siblings' cached prints. The daemon analyzes one season per
tick (keeping the watcher responsive), after new media settles and while
enrichment is idle — enrichment may rewrite files, which would immediately
re-stale fresh fingerprints; `--once` drains everything before exiting. Seasons
with unreachable files (an unmounted share) are skipped and retried later. On by
default; an optional `[segments]` section in `media-scanner.toml` turns it off
(`auto = false`) or points at a specific ffmpeg (`ffmpeg_path`, falling back to
the `[enrich]` one). Renditions of the same episode are never matched against
each other, and a near-total match between two "different" episodes is rejected
as mislabeled duplicate content rather than reported as an intro. If detection
misfires on a show, drop an `.edl` beside the episode — it wins outright.

Fullscreen is taken by the box around the video rather than the video itself, so
the skip button (and the native controls) stay available. The native controls'
fullscreen button is hidden in favour of the page's own (top right of the video),
a double-click on the video, or `f` — a browser spends the click's gesture on the
video-only fullscreen, so it cannot be redirected after the fact. Where the native
button survives (Firefox) it still gives the bare video. iPhones use the system's
own video fullscreen, which nothing can overlay.

### Viewer profiles: who's watching, and where they left off

The web pages keep track, per viewer, of what has been watched and where each
program was left — so "which Curb episode was I on?" is answered by the home
page. This is a household server, so a profile is just a name: the home page
(and `/profiles`) shows a face per profile, Disney-style, plus an "add" one;
choosing one sets a year-long cookie on that browser and nothing else — no
password, no email. The bar on every page ends with the viewer's initials, linking
back to the picker to switch, and the picker's "Remove a profile…" mode deletes one
along with its history, after a confirmation page that asks for the word "remove"
to be typed.

The player reports to the server sparingly, as beacons so they survive the page
going away: **where it is** when the viewer leaves (the page unloads, the tab goes
hidden — the phone case — or the next episode is swapped in) and once a minute
while playback runs (so a browser killed outright loses at most a minute), and
**that it finished** when a program plays to its end. Leaving inside the last 5%
of the running time counts as finishing too. With that, per profile:

- **Continue watching**: a row of posters on the home page and above every listing —
  programs left part-way, with how far in along the poster's foot, and for a series whose latest activity was a
  finished episode, the episode after it ("up next"), latest activity first, each
  captioned with where it stands and linking straight into the player. It is
  narrowed to what lies under the page: Recently Added lists only items that are
  recently added, By Franchise only films in some franchise; the home page has
  everything. A series or season page has its Play button instead. Each page shows at
  most `continue_count` entries (12 by default), the most recent under that page. The
  section folds away at a click on its heading, and the browser remembers the choice.
  The × on a poster (or a right click /
  long press on it) removes the entry, after a confirmation, and forgets the
  position with it, so the program starts over when played again.
- **Resume**: opening a program the profile left part-way seeks to that spot
  (with the existing "start from the beginning" note); a `#123s` fragment in the
  URL still wins.
- **Seen ticks**: every episode row leads with a checkbox, a film's poster has one in
  its corner (on hover until ticked), and the detail page has a "Seen" button — tick or
  untick by hand; a note beside the title reads
  "12:34 left · yesterday" or "watched 3 days ago"; a tick asks before it takes, and
  a × beside a "left" note (on hover) forgets that position — a spot check of a
  new file is not a viewing — which also takes it out of Continue watching.
  The series ratings grid rings seen episodes (dashed for part-way).

Two guards, since anything on the LAN can call these: at most `max_profiles`
profiles (10 unless `media-server.toml` says otherwise — the add tile disappears
at the cap), and the writes (position reports, seen ticks, adding a profile) pass
a token bucket per claimed profile (60 in hand, one back every 2 s) under a
global one (600, ten a second); past that the answer is 429 and the state is
simply not written.

Another system on the network can share the same record: `GET /api/watch` gives every
profile's watch state as JSON, whole each time, and it reports back through the same
addresses the player here uses, naming the profile in the `Cookie` header.
[docs/gateway.md](docs/gateway.md) is the full description, written for the IPTV gateway.

State lives in `profiles.db` beside the catalog, owned by the server (the
scanner stays the catalog's only writer). Rows key on the program, not the
file — an episode by series, season and number, a movie by title and year — so
an enrichment remux or a re-catalogue keeps a viewer's history. Music is not
tracked. Without a profile chosen, the pages show none of this and the player
reports nothing, so shared links and UPnP clients are unaffected.

### Link previews when sharing pages

Every page carries Open Graph tags, so a link pasted into a chat or feed unfurls
into a poster / title / description card: series, season, detail, and player
pages all participate, with the type-appropriate context a bare title lacks
("Series S01E03 — Episode Title", "Title (2023)", "Artist — Track"). The
`og:image` points at `/art/{id}/og.jpg`, the poster downscaled to at most 900 px
on the long edge and re-encoded as JPEG — preview scrapers silently drop
full-size posters — and every URL is absolute against the origin the visitor
actually used, HTTPS included. Whether a card appears depends on who fetches it:
iMessage fetches previews from the sender's device, so plain LAN links unfurl
fine there; Slack or Discord fetch from their servers and need the HTTPS
hostname to be reachable from outside.

### HTTPS for the web pages

The browser pages can also be served over TLS on a second port, leaving the UPnP side
untouched — SSDP `LOCATION`, `device.xml`, the SOAP endpoints and every DIDL `<res>` URL
stay plain HTTP on `bind`, because renderers and TVs neither speak HTTPS nor could
validate a private certificate. Add a `[tls]` section to `media-server.toml`:

```toml
[tls]
bind = "0.0.0.0:8443"
hostname = "media.example.net"          # the name the certificate is issued for
cert = "/etc/mediaserver/fullchain.pem"
key = "/etc/mediaserver/privkey.pem"
redirect_pages = false                  # true: plain-port page requests → https://hostname
reload_secs = 3600                      # re-read the files this often (renewals)
```

The same router serves both ports. Pages use relative media URLs, so nothing is
mixed-content over HTTPS; playlists fetched over HTTPS carry `https://` entries for the
host the client used, while the plain port keeps the canonical UPnP URLs. With
`redirect_pages = true`, only HTML pages (`/`, `/browse…`, `/item/…`, `/play/…`,
`/search`) are redirected — media, artwork, playlists, icons and the UPnP endpoints
never are. The certificate and key are re-read every `reload_secs`, so a renewed
certificate needs no restart — as long as the files it reads are the renewed ones (see
below); a missing file or an unbindable port fails at startup.
TLS is rustls with the `ring` provider (pure Rust, no cmake or C toolchain on the Pi).

For the certificate, a public name with a Let's Encrypt certificate obtained via a
DNS-01 challenge works well even for a LAN-only address (the name can resolve to a
private IP; nothing on port 80 needs exposing). Let's Encrypt's `live/` files are
root-only, so have a certbot deploy hook copy each renewal to files the service user can
read — the commented recipe in `deploy/media-server.service` — and point `cert`/`key` at
those; the hourly re-read then picks renewals up automatically. (systemd's
`LoadCredential=` is not a fit here: it copies files once at service start, so a
renewal would need a restart.) HTTPS is a secure context, which is what browser
features like the Media Session API and "Add to Home Screen" require.

To listen on the standard port 443 under the unit's unprivileged user, uncomment
`AmbientCapabilities=CAP_NET_BIND_SERVICE` / `CapabilityBoundingSet=CAP_NET_BIND_SERVICE`
in the unit (or add them as a drop-in with `systemctl edit media-server`), set
`bind = "0.0.0.0:443"`, then `daemon-reload` and restart; generated links omit `:443`.

### Remuxing MKV to MP4

Matroska is fine for TVs and VLC but not for browsers: Firefox won't range-stream it
and Safari won't open it, even when the streams inside are plain H.264/HEVC + AAC.
With `remux_mkv = true` in the `[enrich]` section (or `media-enrich --remux-mkv`),
enrichment rewrites eligible `.mkv` files as `.mp4` with the video and audio streams
copied bit-for-bit — the equivalent of `ffmpeg -i in.mkv -map 0 -c copy -c:s mov_text
-tag:v hvc1 -movflags +faststart out.mp4`. One thing is added: a **stereo AAC twin
inserted ahead of the original as the default track**, for every AC-3 / E-AC-3 track
(which Chrome and Firefox cannot decode in any container) and for the track that plays
by default when it is wider than stereo (Firefox skips a 5.1 AAC track and plays
whatever comes next — a commentary, as likely as not). Browsers play the twin;
receivers, TVs and VLC still find the original behind it. A file this pass made
earlier is recognised by the twin's name and left alone.

Tracks come out named for players' audio menus (Safari, VLC and the like show the
MP4 name box, not the language alone): the twin is "English Stereo Mixdown", and an
original that had no title of its own becomes "English 5.1", "English 5.1 Dolby
Digital Plus", "French Stereo" and so on, from its language tag and layout. A track
that came with a title ("Commentary") keeps it — including on an `.mp4` rewritten in
place, whose titles ffmpeg itself would drop; the pass reads them from the file first.
A raised twin's name carries the gain as well ("English Stereo Mixdown, normalized
+6.0 dB (media-enrich)").

The same twin goes into `.mp4` files, since a rip can arrive as one: when the default
track would earn one, the file is rewritten in place with the twin ahead. This half is
**going forward only**, like loudness: an `.mp4` whose catalog added-at is on or after
`twin_since = "YYYY-MM-DD"` (or, unset, after the pass's first run) is looked at once
and remembered in `enrich-loudness.json`; the existing library is never walked for
it, since every rewrite is a full copy of a multi-gigabyte file. Older ones by hand:
`media-enrich --twin-path "/mnt/media/Movies/The Bourne Identity (2002)"` (a file or
a folder; `--dry-run` lists what would change). It runs **after the loudness step**:
a file that step raised already has a stereo default (its mixdown, see below), so the
plain twin is the fallback for new files loudness left alone — within range, or with
no headroom to raise.

Every `.mkv` in the library is converted, old ones included. `remux_new_only = true` limits
it to those catalogued after its first run under their root, which itself converts nothing;
a folder added to the config later, or a catalog made afresh, starts the same way. The
catalog goes by name, so a file that is renamed or moved counts as new.

Only clean candidates are converted; everything else is listed as "kept as-is" with
the reason: video other than H.264/HEVC/AV1, audio MP4 can't carry natively (DTS,
TrueHD, FLAC, PCM, Vorbis), bitmap subtitles (PGS/VobSub have no MP4 form), Dolby
Vision, or a same-name `.mp4` already present. Bitmap subtitles stop disqualifying a
file when a usable same-stem `.srt` sidecar exists: the bitmap tracks are dropped
(the sidecar covers them), and whenever no text subtitle track survives — that case,
or an `.mkv` with no subtitles at all — the sidecar is embedded as the `mov_text`
track in the same pass. Text subtitles become `mov_text` (ASS
styling is flattened); attachments such as fonts and cover art are dropped; chapters
and language tags carry over. The file is written beside the original, verified with
ffprobe (stream counts, duration), given the original's mtime, renamed into place, and
only then is the `.mkv` removed — sidecars (`.nfo`, `-poster.jpg`, `.srt`) share the
stem and stay valid, and the catalog carries the original's added-at date across the
change so Recently Added doesn't fill with conversions. `--dry-run` shows the full plan
(it only probes). Opt-in; needs `ffmpeg` (`ffmpeg_path`) and `ffprobe`.

### Loudness: films mastered far below everything else

A theatrical mix can sit 15 dB under a TV episode — Halloween (1978) measures
−38 LUFS where −24 is usual — which means riding the volume between programs. No
player honours a gain tag on a video file, so the only fix that reaches every client
(VLC, a TV's own app, the web player) is a track in the file. With
`normalize_loudness = true` in the `[enrich]` section (or `media-enrich
--normalize-loudness`), enrichment measures the default audio track of **newly
arrived** videos — EBU R 128 integrated loudness and true peak, one audio-only decode,
a minute or two per film — and, when a track is well under the target *and* its peaks
leave room, adds a copy raised by a **plain linear gain** as the new default track,
with the original right behind it:

```
loudness: Movies/Halloween (1978).mp4 — -38.2 LUFS, peak -12.3 dBTP: added a +9.0 dB
          stereo mixdown and a +10.2 dB 5.1 track (now -30.1 LUFS, peak -2.4 dBTP;
          -28.0 LUFS, peak -2.1 dBTP); the original follows
```

Nothing is ever compressed or limited. The gain is the smaller of what the target
asks for and what the track's own headroom allows (peaks stay under −2 dBTP), so the
mix is untouched and cannot clip; a quiet file whose peaks already sit near full scale
is reported and left alone, since raising it would take dynamic-range compression —
a change to the mix, which is not this tool's to make. Files within `loudness_min_gain`
(4 dB) of `loudness_target` (−24 LUFS) are left alone too, which is most of them.

- **Going forward only.** "Newly arrived" is the catalog's word: a file whose added-at
  is on or after `loudness_since = "YYYY-MM-DD"`, or — with no date set — after this
  step's first run. The existing library is never walked for this. To do one older
  film (or a folder), name it: `media-enrich --loudness-path "/mnt/media/Movies/Halloween
  (1978).mp4"`, with `--dry-run` to see the numbers only.
- **The raised tracks** are AAC. A mono or stereo source gets one, raised in place,
  named "English Stereo, normalized +10.2 dB (media-enrich)". A source wider than
  stereo gets **two**: a stereo mixdown first, as the default — the track browsers can
  play (Firefox skips 5.1 AAC), so a file this step raised needs no separate twin —
  and the same raise in the source's own layout behind it ("English 5.1, normalized
  +10.2 dB (media-enrich)") for receivers and VLC; the original follows both. The
  mixdown is measured and raised on its own, since a downmix sits a little lower and
  peaks differently (one extra decode, for quiet wide files only). The names are also
  how a later run knows the file is done. Every other stream is copied bit-for-bit,
  the caption record survives, and the file keeps its mtime.
- **With remuxing**, the stereo AAC twin is an encode already, so a quiet one is
  raised as it is made ("English Stereo Mixdown, normalized +9.0 dB") at no cost in
  quality, with the raised copy in the source layout behind it just as above; a bare
  twin from an earlier remux is replaced by raised ones made afresh from the Dolby or
  multichannel original behind it, rather than stacked on.
- Like the other steps that replace a media file, the mux goes to a temp file beside
  the original and is verified — stream census, duration, and a measurement of the
  new track against the arithmetic — before an atomic rename. What each file measured
  is remembered beside the catalog (`enrich-loudness.json`), so nothing is decoded
  twice. Opt-in; needs `ffmpeg` and `ffprobe`.

## Security posture

Everything here is unauthenticated by design — it is a LAN media server — so the
threat model is a compromised device on the LAN (any HTTP, SOAP or SSDP traffic) and
hostile content on the share (crafted media files, sidecars and filenames written by
anything that can reach it). The controls that follow from that:

- **Pages.** Every catalog-derived string is escaped into HTML/XML; the IMDb id is
  additionally validated (`tt` + digits) at ingest and at render. Every response
  carries `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`,
  `Referrer-Policy: no-referrer` and a Content-Security-Policy that allows exactly one
  inline script — the player's, by SHA-256 hash — so an escaping slip cannot run
  script. Art is served with a MIME type sniffed from the bytes (JPEG/PNG/GIF/WebP/BMP),
  never from a tag or extension; anything else is refused.
- **Share content.** Sidecars (.nfo, .srt, .edl, music.toml, posters) are read through
  `media_db::sidecar`: bounded in size (8 MiB text, 32 MiB images) and never through
  symlinks; the enricher writes them atomically (temp + rename) and refuses a symlink
  at the target; the watcher never catalogs a symlinked media file. NFO values are
  stripped of control characters and bounded; the MP4/Matroska title parser reads at
  most 64 KiB of a title and walks boxes with overflow-safe arithmetic; per-file
  extraction is wrapped so a parser panic marks the row error instead of stopping the
  scanner; preview-image decoding runs under pixel and allocation limits.
- **Requests.** SOAP bodies are capped at 2 MiB by the framework and parsed by a
  pull parser with no entity expansion; paging arithmetic saturates; search honours at
  most 12 distinct terms; object ids reject control characters; ffprobe/ffmpeg spawns
  share a two-permit semaphore and a "no captions" result is cached, so a burst of
  requests cannot fork a process apiece. The `/audio/{id}.flac` stream holds a permit
  for its whole run and its ffmpeg dies with the connection, so at most two decodes
  exist at once and an abandoned request costs nothing further; the sample rate is
  bounded and the channel option is a fixed choice, not a filter string.
- **SSDP.** M-SEARCH is answered only for sources on a directly attached network (so a
  forged source cannot use the responder as an amplifier) and within a reply budget
  (25/s, bursts of 100); the announcer also validates the UUID it relays and caps the
  device.xml it reads. Its own port serves that one document and nothing else, with
  each exchange bounded in size and time.
- **Services.** The systemd units in `deploy/` run as an unprivileged user with
  `ProtectSystem=strict`, no capabilities, a syscall allow-list, no device or kernel
  access, and a memory ceiling. Re-copy them after pulling this change. Run
  `cargo audit` now and then; the RustSec advisories against quick-xml 0.37 are what
  prompted the move to 0.41.

## Not implemented (v1)

- `ContainerUpdateIDs` in events — only `SystemUpdateID` is evented; Browse replies
  carry the current id for every container.
- DLNA.ORG_PN media profiles — protocolInfo is the permissive generic form, which VLC,
  BubbleUPnP, and most TVs accept.
- Transcoding.
