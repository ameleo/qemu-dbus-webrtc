# Video quality

How sharp the picture is at a given bitrate, for each of the server's encoders, against an
H.264 encoder tuned for low latency. Measured on 2026-12-22, on one host; the script that
produces these figures is public, so they can be checked and repeated on other hardware.

## In short

- **Text: AV1 needs about a quarter of H.264's bitrate.** On scrolling text, AV1 at 2 Mbit/s
  (38.2 dB) is close to x264 at 8 Mbit/s (39.5 dB), and at 4 Mbit/s it is 15 dB ahead. With
  8 Mbit/s allowed, it stops at 4.2 Mbit/s: the picture is already nearly exact.
- **Video: the hardware encoders need about half.** On a film clip, AV1 at 2 Mbit/s
  (VMAF 97.6) is above x264 at 4 Mbit/s (96.4); HEVC and VP9 are close behind AV1.
- **Coloured text: 4:4:4 is what keeps colours sharp.** In 4:2:0, every encoder stays near
  26 dB on the colour planes whatever the bitrate; in 4:4:4, VP9 reaches 41.1 dB and HEVC
  37.4 dB at 8 Mbit/s.
- **AV1 is the right default**, as the server has it. On this GPU, HEVC is weak on scrolling
  text, below x264 from 4 Mbit/s up, though level with AV1 on video.

## Results

Higher is better. Each point is placed at the bitrate the encoder actually used.

![Scrolling text: PSNR of the luma plane against bitrate](images/quality-text.svg)

![Coloured text: PSNR of the U plane against bitrate](images/quality-text-colour.svg)

![Video: VMAF against bitrate](images/quality-video.svg)

The figures, the method (scenes, encoder settings, scoring, versions) and the limits of the
measurement are in qdw-video's README,
[Quality against bitrate](https://github.com/ameleo/qdw-video#quality-against-bitrate), with
the script that repeats it on other hardware.

## On a real connection

The quality a user sees also depends on the network: the server adapts the bitrate to the
measured capacity, and on the host's own network goes up to the codec's highest level.
