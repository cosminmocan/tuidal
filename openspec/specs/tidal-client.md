# Tidal Client

`src/session.rs` sends authenticated requests to `https://api.tidal.com/v1`; `src/tidal.rs` turns the answers into the app's models. Every call carries `sessionId` and `countryCode`, looked up once per access token through `GET sessions`.

## Session

- Session file: `~/.config/tidal-tui/tidalapi_session.json`, mode `0600`, replaced atomically. It keeps tidalapi's format (`{"access_token": {"data": "..."}, ...}`).
- The token is refreshed when it has under 5 minutes left, or when Tidal answers that it expired (sub-status `11003`). A request is retried once.
- Only one refresh runs at a time: a mutex inside the process and a file lock between processes.
- `429` pauses all requests for `Retry-After` or 60 seconds; an abuse or suspension `403` for 30 minutes.

## OAuth client

- Read from the installed `tidalapi` by running `$TUIDAL_PYTHON_PATH` (default `python3`), then kept in `~/.config/tidal-tui/oauth_client.json`, mode `0600`.
- A token refresh uses the saved copy. A login asks tidalapi again and falls back to the saved copy.
- It is not part of this repository.

## Calls

| Method | Endpoint |
|--------|----------|
| `search` | `search?types=TRACKS` |
| `get_stream_info` | `tracks/{id}/playbackinfopostpaywall` |
| `get_cover` | `tracks/{id}` |
| `get_track_radio` | `tracks/{id}/radio` |
| `get_album_tracks` | `albums/{id}/tracks` |
| `get_user_playlists` | `users/{user}/playlists` |
| `get_playlist_tracks` | `playlists/{uuid}/tracks` |
| `get_favorite_tracks`, `get_favorite_albums` | `users/{user}/favorites/tracks`, `.../albums`, newest first |
| `get_user_mixes` | `pages/my_collection_my_mixes` |
| `get_mix_tracks` | `pages/mix?mixId=...` |
| `get_new_releases` | the `NEW_RELEASE_MIX`, or else the first mix |

## Rules

- Lists are fetched in pages of 10,000, the most Tidal allows. Its order is not stable between requests, so small pages repeat some entries and lose others. The next page starts at `offset + limit`, not at the number of entries received, because Tidal leaves unavailable entries out.
- Entries that lack an id or a title are skipped.
- Videos and video mixes are left out, since the player has no use for them.
- Playlist ids may only contain letters, digits and dashes, because they become part of the path.
