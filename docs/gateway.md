# Using this media server from the gateway

For whoever builds the gateway side. It covers listing the library with its
season numbers and stream details, and keeping one shared record of who has
watched what, so a film started on the gateway resumes here and the reverse.

Server: port 8200 on the media server, `http://192.168.0.10:8200` in the examples
here. Put its real address in place of that one. Plain HTTP, no login. Call it from the
gateway's backend, not from its web pages: there are no CORS headers, so a
browser would block the answers.

To tell whether the server is new enough: `GET /api/watch` answers `200` with
JSON. An older version answers `405`.

## The one rule for watch progress

**For titles from this library, this server holds the record.** Read it from
here and report to here; don't keep a second copy to reconcile. The gateway
can't play these titles while this server is down anyway, so there is no
offline case, and nothing to merge.

- Report only what a viewer did on the gateway. Never send back something you
  read from here: it would count as fresh activity.
- Send reports as they happen. They are stamped on arrival, so a late one
  overwrites newer progress.

## Profiles

Match people by name, ignoring case (names are unique here). Remember the
numeric `id` for each match, and check it against `GET /api/watch` now and
then: a removed profile takes its id with it. People missing here can be added
at `http://192.168.0.10:8200/profiles`, up to 10 in all.

## Reading: `GET /api/watch`

Every profile with everything it has watched, latest first.
`GET /api/watch?profile=1` gives just one; an unknown id gives an empty
`profiles` list.

```json
{
  "now": 1798581613,
  "profiles": [
    {
      "id": 1,
      "name": "Alex",
      "watch": [
        {
          "items": [274], "kind": "tv",
          "series": "House of the Dragon", "season": 3, "episode": 3,
          "title": "Rhaenyra Triumphant",
          "position": 702.594, "duration": 1500.0,
          "seen": false, "dismissed": false, "updated_at": 1798581273
        },
        {
          "items": [231, 604], "kind": "movies",
          "title": "28 Years Later", "year": 2025,
          "position": 5000.0, "duration": 6900.0,
          "seen": false, "dismissed": false, "updated_at": 1798581176
        }
      ]
    }
  ]
}
```

| Field | Meaning |
|---|---|
| `items` | every copy of the program, such as a 4K and an HD file. Match if **any** of them is an id you hold |
| `kind` | `movies` or `tv`. Music isn't tracked |
| `series`, `season`, `episode`, `year` | left out when they don't apply or aren't known |
| `position` | seconds in; `0` means nothing to resume |
| `duration` | seconds, or `null` if never reported |
| `seen` | watched to the end, or ticked by hand. Can be true with a position: it is being watched again |
| `dismissed` | taken off Continue watching by hand. Don't offer it there until it is played again |
| `updated_at` | last activity, Unix seconds by this server's clock. `now` is that clock at the time of the answer |

It is always the complete state, never a list of changes. **A program that
isn't listed has no state**, so replace what you had rather than adding to it:
forgetting a position removes the entry, and dismissing one doesn't change its
`updated_at`. Asking when a page opens, or once a minute, is fine.

To build Continue watching as this server does: take entries with a position
that aren't dismissed; for a series, only its latest activity counts, and if
that episode was finished, offer the next unseen one. Ignore positions under
10 seconds when resuming.

## Reporting

Say who is watching with the header `Cookie: profile=<id>`, and send a JSON
body. `id` is any of the program's item ids.

| Request | Body | When |
|---|---|---|
| `POST /api/watch` | `{"id": 274, "event": "tick", "position": 702.6, "duration": 1500}` | once a minute while playing |
| `POST /api/watch` | same, with `"event": "leave"` | when the viewer stops or switches |
| `POST /api/watch` | same, with `"event": "ended"` | when it plays to the end |
| `POST /api/seen` | `{"id": 274, "seen": true}` | marked or unmarked by hand. Either way the position is cleared |
| `POST /api/forget` | `{"id": 274}` | start over next time; a seen mark stays |
| `POST /api/dismiss` | `{"id": 274}` | off Continue watching, position forgotten. For an episode this covers the whole series |

Times are seconds. Send `duration` when you know it. A `tick` or `leave` in
the last 5% counts as finished, so the credits need no special handling.

Answers:

| Status | Meaning |
|---|---|
| `204` | accepted. **`/api/watch` also gives this, and records nothing, when the profile is missing or unknown** |
| `200` | accepted, from `/api/seen` and `/api/forget`; the body is a note for this server's own pages |
| `400` | the body isn't right |
| `401` | no such profile (`seen`, `forget`, `dismiss`) |
| `404` | no such item. Its id is out of date: list the library again |
| `429` | too many at once. Wait for `Retry-After` (seconds) and resend |

The limit is 60 reports in a burst per profile, then one every two seconds.
Normal viewing is far below it; copying over an old history is not.

## Listing the library over UPnP

ContentDirectory `Browse` at `POST /control/cds`, or discover it through
`/device.xml`. Two containers cover everything, once each:

- `mv:all`: every film.
- `tv`: open the containers whose id starts with `tv:ser:`, then each season,
  then its episodes. Skip `tv:recent`, `tv:4k` and `tv:dir`, which repeat them.

Treat other container ids as opaque. `RequestedCount` 0 returns everything.

`Search` works too, but **sends 500 items at most per answer**, whatever
`RequestedCount` says. `TotalMatches` is the real count: raise `StartingIndex` by
`NumberReturned` until you have them all. If `UpdateID` changes on the way, the
library did too, so start again. `upnp:class derivedfrom` with
`object.item.videoItem` finds films and episodes, with
`object.item.videoItem.movie` films only. Results come by title;
`SortCriteria` is ignored.

An item's id is `it:274`; **the number is the id used above**. An item with
several copies has one `<res>` each, best first, with that copy's own number
in its `/media/<id>` address. Streams support seeking by byte range.

| Where | What | Example |
|---|---|---|
| `dc:title` | dressed up for simple players: `Heat (1995)`, `03 - Rhaenyra Triumphant` | |
| `dc:date` | an episode's air date; for a film the year only, so ignore the month and day | `2024-06-30`, `1995-01-01` |
| `dc:description` | to show as it is: the IMDb rating, the tagline, then the plot | `IMDb 8.3/10 · A Los Angeles crime saga. · Obsessive master thief…` |
| `upnp:longDescription`, `xbmc:rating` | the plot alone, the rating alone | `8.3` |
| `upnp:genre` | in one element; an episode's is its series' | `Crime, Drama` |
| `upnp:rating` | age certificate; an episode's is its series' | `R`, `TV-MA` |
| `dc:publisher` | studios, or a series' networks, one element each | `HBO` |
| `upnp:actor@role` | up to ten leads, one element each; an episode's are its series' | `Al Pacino` |
| `upnp:programTitle` | episode title, undecorated | `Rhaenyra Triumphant` |
| `upnp:seriesTitle` | series name, undecorated | `House of the Dragon` |
| `upnp:episodeSeason` | season number; `0` is Specials | `3` |
| `upnp:episodeNumber` | episode number | `3` |
| `xbmc:uniqueidentifier` | IMDb id: a film's, an episode's own, or on a series container the series' | `tt0113277` |
| `dc:language` | audio languages of the best copy, one element each | `en` |
| `upnp:albumArtURI` | poster; on a folder such as a genre, a picture made from its posters, at an address that changes with it | |
| `res@duration`, `@resolution`, `@size` | the usual | `1:55:06`, `3840x2160` |
| `res@sampleFrequency`, `@nrAudioChannels`, `@bitsPerSample` | first audio track | `48000`, `6`, `24` |
| `res@rms:videoCodec`, `@rms:audioCodec` | ffprobe's names | `hevc`, `eac3` |
| `res@rms:videoBitDepth` | bits per component | `10` |
| `res@rms:dynamicRange` | `sdr`, `hdr10`, `hlg` or `dolby-vision`, the last with its fallback after a comma | `dolby-vision,hdr10` |
| `res@rms:audioLanguages` | that copy's audio languages, in track order | `en,fr` |

Namespaces: `xbmc` is `urn:schemas-xbmc-org:metadata-1-0/`, `rms` is
`urn:schemas-rust-mediaserver:metadata-1-0/`. Anything unknown is left out.

**Keeping up to date.** List again when `GetSystemUpdateID` changes, or
subscribe to `/event/cds`. That number starts again at 1 when the server
restarts, so also list again once a day. An item id can change when a file is
renamed or replaced; recognise a program by its IMDb id, or by series, season
and episode, and take the new id.

## Checking it works

1. Play a film from this library on the gateway for a minute, then stop.
2. `GET /api/watch` shows it at the top for that person, with the position.
3. Open `http://192.168.0.10:8200/` as the same person: it is under Continue
   watching, and plays from there.
4. Play on for a minute there, then resume on the gateway: it starts from the
   new place.
