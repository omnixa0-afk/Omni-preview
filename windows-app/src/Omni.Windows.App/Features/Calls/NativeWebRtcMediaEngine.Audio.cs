using System.Buffers;
using System.Runtime.InteropServices;
using System.Text;

namespace Omni.Windows.App.Features.Calls;

// Audio session wrappers (opus-over-RTP capture + receive/playback) around the native handles.
// Partial of NativeWebRtcMediaEngine split out for size; same class, identical IL, no behaviour change.
internal static partial class NativeWebRtcMediaEngine
{
    /// <summary>
    /// Phase 2a-step4 (2026-05-23): wrapper around the opaque audio
    /// capture+send handle. Each encoded opus RTP packet goes straight to
    /// the packet sink (see <see cref="SetPacketSink"/>). The audio session
    /// is independent of <see cref="Session"/> because it does not share
    /// libwebrtc state.
    /// </summary>
    internal sealed class AudioCaptureSession : IDisposable
    {
        private readonly NativeWebRtcLibrary library;
        private IntPtr handle;

        internal AudioCaptureSession(NativeWebRtcLibrary library, IntPtr handle)
        {
            this.library = library;
            this.handle = handle;
        }

        ~AudioCaptureSession()
        {
            Dispose();
        }

        /// <summary>Where the encoded audio RTP packets go (see <see cref="Session.SetPacketSink"/>).</summary>
        internal void SetPacketSink(IntPtr sink, IntPtr context)
        {
            ThrowIfDisposed();
            ThrowIfFailed(library.AudioCaptureSetPacketSink(handle, sink, context), "audio_capture_set_packet_sink");
        }

        /// <summary>
        /// How long the microphone's raw input has been pure digital zero, ms (since the last
        /// sample that was not, or since capture started). 0 if disposed or the call fails.
        /// </summary>
        internal long ReadDigitalSilenceMs()
        {
            if (handle == IntPtr.Zero)
            {
                return 0;
            }
            NativeWebRtcStatus status = library.AudioCaptureDigitalSilenceMs(handle, out long silenceMs);
            return status == NativeWebRtcStatus.Ok ? silenceMs : 0;
        }

        /// <summary>
        /// Smoothed RMS (0..1) of the mic audio currently being sent — the self tile's speaking
        /// level. Returns 0 if disposed or the native call fails (a level readout must never
        /// throw into the UI poll loop).
        /// </summary>
        internal float ReadLevel()
        {
            if (handle == IntPtr.Zero)
            {
                return 0f;
            }
            NativeWebRtcStatus status = library.AudioCaptureLevel(handle, out float level);
            return status == NativeWebRtcStatus.Ok ? level : 0f;
        }

        public void Dispose()
        {
            IntPtr current = Interlocked.Exchange(ref handle, IntPtr.Zero);
            if (current != IntPtr.Zero)
            {
                library.AudioCaptureDestroy(current);
                GC.SuppressFinalize(this);
            }
        }

        private void ThrowIfDisposed()
        {
            if (handle == IntPtr.Zero)
            {
                throw new ObjectDisposedException(nameof(AudioCaptureSession));
            }
        }
    }
}
