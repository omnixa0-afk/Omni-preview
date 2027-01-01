# Native media module

Capture, codecs, playback and the call engine of Omni, in C++ over libwebrtc. The core and the shells use it
through one C header, `include/omni_webrtc_media.h`.

- Calls, screen shares and remote sessions run on libwebrtc's `webrtc::Call`, without PeerConnection, ICE or DTLS.
  RTP and RTCP packets go to the Rust core, which encrypts them and sends them as datagrams of the mesh.
- Congestion control is GoogCC. All feedback is ordinary RTCP.
- Sound is Opus with libwebrtc's audio processing; devices are WASAPI on Windows and AAudio on Android.
- H.264 and HEVC are hardware only: on Windows NVENC and Media Foundation encode, Media Foundation decodes H.264 and the
  card itself HEVC (`src/omni_d3d11_hevc_decoder.h`); on Android MediaCodec does both. AV1 also has a
  software path. A codec is offered only when it works on the device; on Windows a short encode and decode test
  decides.

Without libwebrtc the module builds as a stub: the app runs, but calls do not work.

## Build

libwebrtc is a large checkout outside the repository, pinned to one revision in
`scripts/bootstrap-libwebrtc.ps1`. For Windows:

```powershell
powershell -ExecutionPolicy Bypass -File .\scripts\bootstrap-libwebrtc.ps1 -Sync -RunHooks
powershell -ExecutionPolicy Bypass -File .\scripts\build-libwebrtc.ps1
powershell -ExecutionPolicy Bypass -File .\scripts\build-omni-webrtc-media.ps1 -Configuration Release -UseLibWebRtc
```

The last script also runs the smoke tests from `tests/`. The Android build is described in
[`android-app/README.md`](../../android-app/README.md).
