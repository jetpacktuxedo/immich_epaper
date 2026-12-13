# Immich e-paper frame service

The first milestone serves a fixed, lossless 480×800 PNG at `/frame.png` to verify the ESPHome display path. The test card has six color swatches and a Floyd–Steinberg-dithered photo. No Immich configuration is needed yet.

## Run the test server

On a Docker host reachable from the frame:

```sh
export FRAME_API_KEY="$(openssl rand -hex 32)"
docker build -t immich-epaper .
docker run --rm --init --name immich-epaper -p 8080:8080 -e FRAME_API_KEY immich-epaper
```

Save the generated key as `epaper_frame_key` in your ESPHome `secrets.yaml`. Set `epaper_frame_url` to `http://<docker-host>:8080/frame.png` on your LAN, or use the HTTPS URL of your reverse proxy. The same key goes in the `X-API-Key` header when testing with `curl`.

## Test the PhotoPainter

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

The first successful download should refresh the panel once. Expect black, white, red, green, blue, and yellow across the top from left to right, above an upright portrait. Later polls should log HTTP `304` and leave the display alone. Temporarily shorten the polling interval to `2min` to check this without waiting 15 minutes.

Test photo: NASA's public-domain portrait of Eileen Collins, via [scikit-image](https://scikit-image.org/docs/0.25.x/api/skimage.data.html#skimage.data.astronaut).
