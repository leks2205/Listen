# Privacy and security

Listen has no server of its own. This page lists what leaves your computer, where it goes and why, how secrets are stored, and what you can turn off. The short version: no telemetry, no analytics and no account with the project. Listen talks only to the servers and services you set up, plus the ones listed below.

## What goes where

| Destination | When | What is sent |
|---|---|---|
| **Your music servers** (Navidrome, OpenSubsonic, Jellyfin) | Whenever you use them | Your login, browsing and search requests, stream requests, favourites and ratings, playlist changes, and play reports ("scrobbles") so the server knows what you listened to. What the server does with them (for example forwarding to Last.fm) is up to the server. |
| **YouTube Music** | Only if you add a YouTube Music source | Requests to YouTube Music for your library, search and playback, made with the session cookies of the browser you picked. The helper program yt-dlp contacts YouTube to find the audio stream. Cookies are read from your browser at each start and go only to YouTube. See [YouTube Music](../getting-started/youtube-music.md). |
| **Lyrics providers** | When lyrics are shown and lyrics fetching is on (default) | Song title and artist, for some providers also album and length, to the providers you enabled in the lyrics settings: lrclib.net and NetEase by default, Genius and SimpMusic if you add them. Lyrics stored in your files or on your server are used first if you ask for that. |
| **Translation services** | Only if you switch on lyrics translation and enter your own key | The lyrics text, to Microsoft Azure Translator or Google Cloud Translation, whichever you choose. |
| **Your vocab-hub** (Lute) | Only if you enter its address in the lyrics settings | Reads your Lute word list. With **WORDS** on or the **Learnable songs** mix open: the Korean words of the songs' lyrics, to count which ones you know. Listen never writes to Lute. |
| **Google Gemini** | Only with the AI DJ turned on and your own key | Song titles and artists the DJ picks from (with the listening history on: how often and how long ago you played each of them), the DJ's spoken lines, your "Details for the DJ" and your requests from "Tell the DJ". With **Gemini** as lyrics translation provider or with **WORDS** in the lyrics view: the song's lyrics lines (for translation only the non-Latin lines). With the full-screen **About** tab open: the playing song's title, artists, album and year, which Gemini looks up with Google Search. Outside the EU, UK and Switzerland, Google may use free-tier requests to improve its products; see [AI DJ](../dj/ai-dj.md). |
| **MusicBrainz, Cover Art Archive, iTunes, Deezer** | Only when you rip a CD (Linux) | The disc's table of contents and ID to MusicBrainz; the release to the Cover Art Archive; a search by album and artist to the iTunes Search API and the Deezer API. See [CD ripping](cd-ripping.md). |
| **MusicBrainz** | With the full-screen **About** tab open and a Gemini key set | The playing song's title and first artist (a search), or its MusicBrainz recording id, to read the credits. |
| **Last.fm** | Only if you enter a Last.fm API key in the Discord settings | Artist and album, to look up a cover for your Discord status. |
| **Discord** | Only with **Discord Rich Presence** on (Settings → Window) | Song title, artist and album, play state and time, shown on your Discord profile, through the Discord app running on your computer. A server cover is sent only if you enable that option and your server is on a public address. See [Discord status](../integration/discord.md). |
| **GitHub** | Update checks (default: at start), and when you press **Check now** or install an update | A request for the project's public releases. No account and no personal data besides what any web request reveals (your IP address and the Listen version in the user agent). Downloads are verified against the release's `SHA256SUMS`. Listen also downloads the beat-detection model for [song analysis](../dj/analysis.md) once, about 11 MB, from GitHub. |
| **Your listen-server** | Only if you enter its address and token in **Settings → Advanced → Listening history** | With **Merge with other devices** on: your plays and skips, and the plays you remove. With **Continue on other devices** on: what this computer plays (song, position and queue). **New from your artists** and **Describe it** send their requests there too. See [Continue on another device](../integration/handoff.md). |
| **Artist link buttons** | When you click one | Opens the browser at Last.fm, MusicBrainz, ListenBrainz, Qobuz or Spotify. Listen itself sends nothing. |

Anything not in this table does not leave your computer. Music from your servers goes straight to your computer, not through anyone else.

You can turn off lyrics fetching, update checks, Discord, the AI DJ, song analysis and CD ripping individually in Settings.

## What stays on your computer

- **Listening history.** Songs, server and time are saved in a file on your computer. They leave it only with **Merge with other devices** on, and then only to your own listen-server (see the table above). Switch **Record listening history** off or use **Don't record this session** in **Settings → Advanced → Listening history**. You can export or delete the history there. See [History, statistics and mixes](../using/history.md).
- **New from your artists.** With **Merge with other devices** on, Home asks your own listen-server for the new releases it found. The server reads the YouTube Music pages of the artists you follow and play most, with the YouTube Music session the phone shared with it; nothing goes anywhere else. See [Home](../using/library.md#home).
- **Describe it.** The description you type on the search page goes to your own listen-server only. The listen-embed job (only if you run it) sends the artist and title of each analysed song to Gemini once for search tags, with your Gemini key, and fetches a 30-second clip of each song from YouTube Music or your Navidrome server; see [Search](../using/search.md#describe-it).
- **Song analysis results** (tempo, key, sections) are stored locally, or in a folder you choose and sync yourself.
- **Settings, queue and caches** are plain files in Listen's folders; see [Files and folders](../reference/files.md).

## Passwords, tokens and keys

Passwords, tokens and API keys are not stored in `config.toml`. They go to:

1. The **system keyring**: Secret Service (for example KDE Wallet or GNOME Keyring) on Linux, Windows Credential Manager on Windows.
2. A **credentials file**, `credentials.toml` in the config folder, when no keyring is available or it refuses a value. On Linux only your user can read it (permissions 0600); on Windows it lives in your user profile.

**Settings → General → Servers → Password storage** shows which is in use and lets you choose **System keyring** or **File only**. Switching moves the stored secrets. The file stores secrets in plain text, protected only by the permissions of your account, so prefer the keyring when you have one. If the keyring does not work, see [Troubleshooting](troubleshooting.md#keyring-unavailable).

The Gemini key, the MCP token and the remote-control password are stored the same way. The optional Last.fm key and the lyrics translation key are plain settings in `config.toml`; keep that in mind before you share the file.

## Logs and diagnostics

Log files stay on your computer. Cookies are not written to them, and the addresses of songs only without their login (`t=***`). When you export diagnostics, Listen also removes passwords, tokens, cookies, keys and the login part of URLs. Server addresses and song names in the logs are not removed. Nothing is uploaded; you decide whom to send the zip to. Details: [Backup, logs and diagnostics](backup.md).

## Letting other programs and devices in

Listen has two small servers, both off by default. Turn on only what you use.

| Feature | Address | Protection |
|---|---|---|
| **Remote control** (phone page and Feishin-compatible remote) | Port 4333. Other devices can connect only when a user name **and** a password are set; without both the page is only offered on this computer (`127.0.0.1`), whatever the address setting says. | HTTP basic authentication with that user name and password, over plain HTTP, so use it only on a network you trust. |
| **MCP server** (AI assistants such as Claude Code or Claude Desktop) | `http://127.0.0.1:4334/mcp`, this computer only unless you switch on **Allow other computers** | A secret token that every request must carry. Anything holding the token can control Listen, including settings (but not which program plays or where your history goes), your playlists on your servers and your Gemini quota. **New token** disconnects all clients. |

Neither server returns passwords, cookies, API keys or the token itself. See [Remote control](../integration/remote.md) and [MCP server](../integration/mcp.md). Neither should be exposed to the internet.

## Single instance and local sockets

Listen runs once per user. A second start talks to the first through a local socket (Linux: in `$XDG_RUNTIME_DIR`) or lock file (Windows) and exits. If the first one does not answer because it hangs while closing, the new start waits up to about 12 seconds for it to go, then ends it and its players and starts normally. The audio player mpv is controlled through a private local socket. Neither is reachable from the network.

## Reading browser cookies (YouTube Music)

To sign in to YouTube Music, Listen reads the cookies of `youtube.com` and `music.youtube.com` from the browser profile you pick, and only then. It stores which profile and channel to use, not the cookies. Because this looks unusual to some antivirus programs, they may warn about Listen on Windows; see [Troubleshooting](troubleshooting.md#windows-smartscreen-or-antivirus-warns-about-listen).

YouTube Music support is unofficial and not affiliated with Google or YouTube. You use your own account at your own risk.

## Reporting a security problem

If you find a security issue, report it privately to the maintainers through the project's GitHub page rather than in a public issue.
