using Omni.Windows.App.Core;

namespace Omni.Windows.App.Features.Calls;

/// <summary>
/// The viewer's half of remote screen control (docs/decisions/remote-screen-control.md): collects
/// pointer, button, wheel and key input over the sharer's video and hands it to the core, which signs
/// it and sends it toward the sharer.
///
/// Sends happen off the UI thread, one at a time. Pointer moves are thinned to one per 16 ms (the
/// latest position wins); discrete events go at once. While controlling, a keep-alive goes every
/// 100 ms even with nothing new: it carries the core's redundancy window, so a lost batch is made up
/// for, and it tells the sharer we are still here (silence for a second releases our held keys).
/// Stopping lets go of everything we hold.
/// </summary>
internal sealed class ScreenControlViewer : IDisposable
{
    private static readonly TimeSpan KeepAliveInterval = TimeSpan.FromMilliseconds(100);
    private const int PointerIntervalMs = 16;
    // A paste waits for our clipboard change to reach the peer's clipboard — no longer than this.
    private const long PasteWaitMaxMs = 1_000;
    private const int PasteWaitPollMs = 20;

    private readonly Action<(ushort X, ushort Y)?, IReadOnlyList<ScreenInputEventDto>> send;
    private readonly TimeProvider clock;
    private readonly object sync = new();
    private readonly List<ScreenInputEventDto> pending = new();
    private readonly HashSet<string> heldButtons = new(StringComparer.Ordinal);
    private readonly Dictionary<(ushort Vk, ushort Scan), bool> heldKeys = new();
    private readonly ITimer keepAlive;
    private readonly ITimer pointerWake;
    private bool pointerWakeArmed;
    // Keys held back behind a paste that waits for the clipboard, in order (docs/decisions/remote-control-v2.md §3).
    private readonly List<ScreenInputEventDto> heldBack = new();
    private long heldBackUntilMs;
    private (ushort X, ushort Y)? pointer;
    private bool pointerDirty;
    private long? lastBatchTimestamp;
    private bool sending;
    private bool stopped;
    private bool finalBatchSent;
    private long sentBatches;
    private long failedBatches;
    private string lastError = string.Empty;

    internal ScreenControlViewer(RustBridge bridge, string dialogKey, string? sharer)
        : this(dialogKey, sharer, TimeProvider.System,
            (position, events) => bridge.SendScreenControl(dialogKey, sharer, position, events))
    {
    }

    internal ScreenControlViewer(string dialogKey, string? sharer, TimeProvider clock,
        Action<(ushort X, ushort Y)?, IReadOnlyList<ScreenInputEventDto>> send)
    {
        this.clock = clock;
        this.send = send;
        DialogKey = dialogKey;
        Sharer = sharer;
        pointerWake = clock.CreateTimer(_ => Flush(force: false, wake: true), null,
            Timeout.InfiniteTimeSpan, Timeout.InfiniteTimeSpan);
        keepAlive = clock.CreateTimer(_ => Flush(force: true), null, KeepAliveInterval, KeepAliveInterval);
    }

    internal string DialogKey { get; }

    /// True while our newest clipboard change is not yet in the peer's clipboard; null: no shared clipboard.
    internal Func<bool>? PasteMustWait { get; set; }

    /// How many pastes waited for the clipboard (diagnostics).
    internal int PastesHeld { get; private set; }

    /// The sharer's member_pub in a group call; null in 1:1.
    internal string? Sharer { get; }

    internal string Diagnostics
    {
        get
        {
            lock (sync)
            {
                return $"sent={sentBatches} failed={failedBatches}" + (lastError.Length > 0 ? $" last_error={lastError}" : string.Empty);
            }
        }
    }

    /// Pointer at (`x`, `y`), each 0..1 across the shared screen.
    internal void PointerAt(double x, double y)
    {
        lock (sync)
        {
            pointer = (Normalize(x), Normalize(y));
            pointerDirty = true;
        }

        Flush(force: false);
    }

    internal void Button(string button, bool down)
    {
        lock (sync)
        {
            if (down ? !heldButtons.Add(button) : !heldButtons.Remove(button))
            {
                return; // a repeat down or an up we never sent down for
            }

            pending.Add(ScreenInputEventDto.ButtonEvent(button, down));
        }

        Flush(force: true);
    }

    internal void Wheel(short dx, short dy)
    {
        lock (sync)
        {
            pending.Add(ScreenInputEventDto.WheelEvent(dx, dy));
        }

        Flush(force: true);
    }

    internal void Key(ushort vk, ushort scan, bool extended, bool down)
    {
        bool startHolding = false;
        lock (sync)
        {
            bool paste = down && heldBack.Count == 0 &&
                SessionClipboard.IsPaste(vk, heldKeys.Keys.Select(key => key.Vk).ToList());
            if (down)
            {
                heldKeys[(vk, scan)] = extended;
            }
            else if (!heldKeys.Remove((vk, scan)))
            {
                return;
            }

            ScreenInputEventDto key = ScreenInputEventDto.KeyEvent(vk, scan, extended, down);
            if (heldBack.Count > 0)
            {
                heldBack.Add(key); // behind the paste that waits: order is kept
                return;
            }

            if (paste && PasteMustWait?.Invoke() == true)
            {
                heldBack.Add(key);
                heldBackUntilMs = Environment.TickCount64 + PasteWaitMaxMs;
                PastesHeld++;
                startHolding = true;
            }
            else
            {
                pending.Add(key);
            }
        }

        if (startHolding)
        {
            ThreadPool.QueueUserWorkItem(_ => WaitForClipboardThenRelease());
            return;
        }

        Flush(force: true);
    }

    /// Let held keys go once the peer has our clipboard change, or after the longest wait.
    private void WaitForClipboardThenRelease()
    {
        while (true)
        {
            bool waitMore;
            lock (sync)
            {
                waitMore = !stopped && Environment.TickCount64 < heldBackUntilMs;
            }

            if (!waitMore || PasteMustWait?.Invoke() != true)
            {
                break;
            }

            Thread.Sleep(PasteWaitPollMs);
        }

        lock (sync)
        {
            pending.AddRange(heldBack);
            heldBack.Clear();
        }

        Flush(force: true);
    }

    /// Stop controlling: let go of what we hold, then go quiet.
    public void Dispose()
    {
        lock (sync)
        {
            if (stopped)
            {
                return;
            }

            stopped = true;
            pending.AddRange(heldBack); // their presses go first, so the releases below match them
            heldBack.Clear();
            foreach (string button in heldButtons)
            {
                pending.Add(ScreenInputEventDto.ButtonEvent(button, down: false));
            }

            foreach (((ushort vk, ushort scan), bool extended) in heldKeys)
            {
                pending.Add(ScreenInputEventDto.KeyEvent(vk, scan, extended, down: false));
            }

            heldButtons.Clear();
            heldKeys.Clear();
        }

        keepAlive.Dispose();
        pointerWake.Dispose();
        // Goes out even if a send is in flight: that send's completion flushes what is pending.
        Flush(force: true);
    }

    private void Flush(bool force, bool wake = false)
    {
        List<ScreenInputEventDto> events;
        (ushort X, ushort Y)? position;
        lock (sync)
        {
            if (wake)
            {
                pointerWakeArmed = false;
            }

            if (sending || finalBatchSent)
            {
                return;
            }

            long now = clock.GetTimestamp();
            if (!stopped && !force && pending.Count == 0)
            {
                if (!pointerDirty)
                {
                    return;
                }

                // The next move might never come. Wake once at the original deadline,
                // replacing the position on subsequent moves without extending the wait.
                double elapsed = lastBatchTimestamp is long last
                    ? clock.GetElapsedTime(last, now).TotalMilliseconds
                    : PointerIntervalMs;
                if (elapsed < PointerIntervalMs)
                {
                    if (!pointerWakeArmed)
                    {
                        pointerWakeArmed = true;
                        pointerWake.Change(TimeSpan.FromMilliseconds(Math.Ceiling(PointerIntervalMs - elapsed)),
                            Timeout.InfiniteTimeSpan);
                    }
                    return;
                }
            }

            sending = true;
            finalBatchSent = stopped;
            events = new List<ScreenInputEventDto>(pending);
            pending.Clear();
            position = pointer;
            pointerDirty = false;
            lastBatchTimestamp = now;
        }

        ThreadPool.QueueUserWorkItem(_ =>
        {
            try
            {
                send(position, events);
                lock (sync)
                {
                    sentBatches++;
                }
            }
            catch (Exception ex)
            {
                lock (sync)
                {
                    failedBatches++;
                    lastError = ex.Message.Length > 80 ? ex.Message[..80] : ex.Message;
                }
            }
            finally
            {
                bool again;
                lock (sync)
                {
                    sending = false;
                    again = !finalBatchSent && (stopped || pending.Count > 0 || pointerDirty);
                }

                if (again)
                {
                    Flush(force: false);
                }
            }
        });
    }

    private static ushort Normalize(double value) => (ushort)Math.Round(Math.Clamp(value, 0, 1) * 65535);
}
