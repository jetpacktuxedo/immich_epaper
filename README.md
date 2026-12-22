# Immich e-paper frame service

The service picks one photo from an Immich album and serves it as a panel-ready PNG at `/frame.png`. The device sends a separate `X-API-Key` and can request its own size, palette, and color adjustments. All devices use the same source photo until the next rotation.

## Run with Immich

### Immich account and permissions

On Immich 3.2 or newer, share the album directly with the dedicated Immich user as a **Viewer**. A regular, non-admin account is sufficient. Create an API key while signed in as that user with these two permissions:

| API key permission | Used for |
| --- | --- |
| `asset.read` | Finding still photos in the album |
| `asset.view` | Downloading the selected photo's preview |

No `album.read` API key permission is needed: the Viewer role on the album grants the account access. On older Immich versions, search may omit photos owned by another user, even in a shared album.

### Configure the service

Put the Immich key in `IMMICH_API_KEY` and generate a separate `FRAME_API_KEY` with `openssl rand -hex 32`. For Docker Compose, create a `config/` directory and save these settings as `config/secrets.json`:

```json
{
  "FRAME_API_KEY": "your-generated-frame-key",
  "IMMICH_URL": "https://immich.example.net",
  "IMMICH_ALBUM_ID": "your-album-uuid",
  "IMMICH_API_KEY": "your-immich-api-key",
  "ROTATION_INTERVAL_SECS": 900
}
```

| Key | Required | Purpose |
| --- | --- | --- |
| `FRAME_API_KEY` | Yes | Shared secret the frame sends as `X-API-Key`; also the password for `/source` |
| `IMMICH_URL` | With Immich | Immich base URL, without `/api` |
| `IMMICH_ALBUM_ID` | With Immich | Album to pick photos from |
| `IMMICH_API_KEY` | With Immich | Key for the dedicated Immich user |
| `ROTATION_INTERVAL_SECS` | No | Seconds between photos; default `900` |
| `ROTATION_CRON` | No | 6-field cron schedule; overrides the interval |
| `PANEL_PROFILES_FILE` | No | Path to a `panels.json` of panel profiles |

The three `IMMICH_*` keys are all-or-nothing: omit all of them to run in test mode. The same keys may be set as environment variables instead; a present `secrets.json` takes precedence. On a Docker host reachable from the frame:

```sh
chmod 600 config/secrets.json
PUID="$(id -u)" PGID="$(id -g)" docker compose up --build -d
```

Compose publishes port `8080` and mounts `config/` read-only. `PUID` and `PGID` let the container read the owner-only file; you can also put those two values in a local `.env` for subsequent `docker compose up` runs.

### Use the published image

GitHub Actions publishes `ghcr.io/jetpacktuxedo/immich_epaper` for Linux AMD64 and ARM64. Pushes to `main` update `latest` and publish `sha-<commit>`. Publishing a GitHub release builds the release commit and publishes its tag (for example, `:v1.2.3`); `latest` still tracks `main`. Release tags must be Docker-compatible and can't be `latest` or start with `sha-`.

To pull and run it with the same Compose configuration, use `:latest` or substitute a release tag:

```sh
IMMICH_EPAPER_IMAGE=ghcr.io/jetpacktuxedo/immich_epaper:latest \
  PUID="$(id -u)" PGID="$(id -g)" docker compose up --pull always --no-build -d
```

GitHub initially makes new container packages private. For a private package, run `docker login ghcr.io` with a GitHub personal access token (classic) that has `read:packages` and access to the package. Public packages can be pulled without logging in.

### Run without Compose

Save `secrets.json` in the project directory for a direct Docker run:

```sh
chmod 600 secrets.json
docker build -t immich-epaper .
docker run --rm --init --name immich-epaper -p 8080:8080 \
  --user "$(id -u):$(id -g)" \
  --mount "type=bind,source=$PWD/secrets.json,target=/secrets.json,readonly" \
  immich-epaper
```

Both locations are excluded from Git and the Docker build context. The service reads `secrets.json` at startup and uses environment variables only when the file is absent.

The service selects a photo immediately on startup and then on its rotation schedule. It fetches an Immich preview once per selection and renders in response to requests. A failed rotation leaves the last good photo available; an empty album or startup without a usable photo returns `503`. A restart selects a fresh photo.

### Rotation schedule

By default a new photo is selected every 900 seconds. Set `ROTATION_INTERVAL_SECS` in `secrets.json` to change that.

To rotate on a schedule instead, set `ROTATION_CRON`; it takes precedence over the interval. The `cron` crate requires a **6-field** expression (seconds, minutes, hours, day of month, month, day of week), so the usual 5-field `0 12 * * *` is invalid. For example, every day at noon and midnight:

```json
{ "ROTATION_CRON": "0 0 0,12 * * *" }
```

Times use the container's local time zone, which is UTC unless you set `TZ`. Add `TZ: America/New_York` under `environment:` for the service in `compose.yaml`, or pass `-e TZ=America/New_York` to `docker run`. An invalid expression is logged at startup and the service keeps running without rotating, so check `docker compose logs` if frames never change.

## Panel options

The default `photopainter` profile renders 480×800 with the six Spectra E6 colors. Query parameters override the profile defaults:

| Parameter | Values |
| --- | --- |
| `panel` | Profile name; defaults to `photopainter` |
| `width`, `height` | 1–4096 pixels each, up to 2,000,000 pixels total |
| `fit` | `cover` (center crop) or `contain` (center with light padding) |
| `dither` | `floyd-steinberg` (default), `atkinson` (brighter, punchier), `bayer`, or `none` (nearest palette color) |
| `brightness` | Additive adjustment from −1 to 1; neutral is `0` |
| `gamma` | Exponent from 0.1 to 3; neutral is `1` and values below `1` lift shadows and midtones without clipping highlights |
| `contrast`, `red_gain`, `green_gain`, `blue_gain` | Multipliers from 0 to 3; neutral is `1` |
| `saturation` | Color intensity multiplier from 0 to 3; `1` is neutral and `0` removes color before palette matching |

If colors look faded or shadows look crushed, try `/frame.png?gamma=0.85` and compare it to `/frame.png` while the source photo is still selected; `0.8`–`0.9` is the useful range. Gamma lifts shadows and midtones without blowing out highlights, unlike additive `brightness`. For more color, try `saturation=1.25`. Both are applied before dithering, so they change how much colored ink the render uses. Add the values you like to a panel profile’s `settings`.

### Compare settings on the panel

To judge settings on the actual panel instead of a monitor, request `/compare.png`. It takes the same parameters as `/frame.png`, but any parameter may be a comma-separated list with one value per row, and the rows are stacked top to bottom in a single panel-sized image:

```sh
# Floyd–Steinberg on top, Atkinson below, each 480×400
/compare.png?dither=floyd-steinberg,atkinson
# three rows varying dither and gamma together
/compare.png?dither=floyd-steinberg,atkinson,atkinson&gamma=0.85,0.85,0.9
```

Parameters given as single values apply to every row; `panel` can also be a list to compare profiles, for example `panel=photopainter,photopainter-tuned`, where each row uses its profile's own settings and palette. `width` and `height` describe the whole panel; a single `height` is split evenly between the rows, while a list such as `height=400,400` sets each row's height. All lists must have the same number of values. Point `epaper_frame_url` at this URL to show the comparison on the frame. In test mode, `/compare.png` serves the test card like `/frame.png`.

For another panel or persistent calibration defaults, put `panels.json` beside `secrets.json` and add `"PANEL_PROFILES_FILE": "panels.json"` to `secrets.json`. Compose mounts it with the rest of `config/`; for a direct Docker run, add `-v "$PWD/panels.json:/panels.json:ro"`. The profiles file maps panel names to settings and a palette of 2–16 colors. `output_rgb` is the exact color sent to the display driver. Optional `match_rgb` is the color used by the ditherer when matching that ink; it defaults to `output_rgb`. Set it to the color the panel actually shows for that ink (for example, Spectra 6 white renders closer to `#E8E8E8` than `#FFFFFF`), so color matching and error diffusion work against real pigments rather than the driver's idealized values.

```json
{
  "monochrome": {
    "settings": { "width": 800, "height": 600, "contrast": 1.2 },
    "palette": [
      { "output_rgb": [0, 0, 0] },
      { "output_rgb": [255, 255, 255] }
    ]
  }
}
```

Request `/frame.png?panel=monochrome` to use it. An entry named `photopainter` replaces the built-in profile.

## Configure the PhotoPainter

Save the frame key as `epaper_frame_key` in ESPHome `secrets.yaml`. Set `epaper_frame_url` to `http://<docker-host>:8080/frame.png` on your LAN, or the HTTPS URL of your reverse proxy. To tune the image, add query parameters to this URL. The same key goes in the `X-API-Key` header if you fetch the image with `curl`.

In the existing ESPHome config, remove the `immich` block, its `external_components` entry, and the `photo_ready` global. Replace `image` and `script` with the following. Keep `wifi.on_connect` and the interval calling `show_next`, and keep the existing display lambda, `rotation: 270°`, and `update_interval: never`.

```yaml
image:
  - platform: online_image
    id: slideshow_image
    url: !secret epaper_frame_url
    request_headers:
      X-API-Key: !secret epaper_frame_key
    format: PNG
    type: RGB565
    update_interval: never
    on_download_finished:
      - if:
          condition:
            lambda: 'return !cached;'
          then:
            - script.execute: refresh_photo
    on_error:
      - logger.log: "Frame image download failed"

script:
  - id: show_next
    mode: single
    then:
      - if:
          condition:
            not:
              script.is_running: refresh_photo
          then:
            - component.update: slideshow_image
  - id: refresh_photo
    mode: single
    then:
      - component.update: photopainter_display
      - delay: 45s
```

The first successful download refreshes the panel once. Later polls for the same photo and settings should log HTTP `304` and leave the display alone. A `2min` polling interval shows each new photo within two minutes without repainting on unchanged polls. In test-card mode, expect black, white, red, green, blue, and yellow across the top from left to right, above an upright portrait.

Test photo: NASA's public-domain portrait of Eileen Collins, via [scikit-image](https://scikit-image.org/docs/0.25.x/api/skimage.data.html#skimage.data.astronaut).

## Show the source photo in Home Assistant

`/source` serves the untouched Immich preview for the same photo as `/frame.png`. It accepts `X-API-Key` or HTTP Basic auth with username `frame` and `FRAME_API_KEY` as the password. Use HTTPS for the Home Assistant connection.

To use a Home Assistant Template Image, add the URL to Home Assistant's `secrets.yaml`:

```yaml
epaper_source_url: "https://frame:YOUR_FRAME_API_KEY@immich-epaper.example.net/source"
```

Add this to `configuration.yaml`, or append the entry to an existing `template:` block:

```yaml
template:
  - triggers:
      - trigger: homeassistant
        event: start
      - trigger: time_pattern
        minutes: "/1"
    variables:
      source_url: !secret epaper_source_url
    image:
      - name: Photo frame source
        unique_id: photo_frame_source
        url: "{{ source_url }}?refresh={{ as_timestamp(now()) | int }}"
```

The changing query value makes Home Assistant refetch the image. If you want to keep credentials out of URLs and Home Assistant URL error logs, configure a **Generic Camera** instead: use the HTTPS `/source` URL, select Basic authentication, and enter `frame` and `FRAME_API_KEY` in the username and password fields.
