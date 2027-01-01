using System.Runtime.InteropServices;
using System.Text.Json;
using Omni.Windows.App.Core;

namespace Omni.Windows.App.Features.Calls;

/// <summary>
/// The sharer's half of remote screen control (docs/decisions/remote-screen-control.md): injects the
/// input the core already verified — signed by a viewer we granted, in this call, not a replay — into
/// the shared monitor with <c>SendInput</c>.
///
/// What it adds on its own is only what the core cannot know: WHERE the shared monitor is (nothing is
/// injected unless a whole monitor is being shared) and what is held down. Held keys and buttons are
/// let go when the core says events were lost, when a viewer falls silent for a second, and when
/// control or sharing ends — a remote key must never stay stuck down on someone's computer.
///
/// Keys are injected by scan code, like RDP: the viewer presses a physical key and the sharer's own
/// layout decides the character.
///
/// The sharer's own hand wins: while they use their mouse or keyboard, remote input pauses and what
/// a viewer held is let go (<see cref="LocalInputGuard"/>, armed while control is in use).
/// </summary>
internal sealed class ScreenControlInjector : IDisposable
{
    private const long SilenceReleaseMs = 1_000;
    /// The physical-input hooks come off after this long without any remote input.
    private const long GuardIdleMs = 5_000;

    private readonly NativeSink sink;
    private readonly Func<SharedMonitor?> sharedMonitor;
    // Limited access (docs/decisions/remote-control-v2.md §1): presses, wheel and keys that would
    // reach Omni on this computer are dropped (OmniWindowGuard); the pointer still moves.
    private readonly Func<bool> limitedAccess;
    private long protectedAtMs = long.MinValue / 2;
    private long protectedEvents;
    private readonly object sync = new();
    private readonly Dictionary<string, Held> held = new(StringComparer.Ordinal);
    private readonly Timer silenceTimer;
    private readonly LocalInputGuard localInput = new();
    private long lastDeliveryMs;
    private long yieldedBatches;
    private long injectedBatches;
    private long refusedBatches;
    private long releases;
    private long stepsPastAdmin;
    private long failedStepsPastAdmin;
    private (int X, int Y)? lastPointer;
    private SharedMonitor? lastMonitor;
    private SharedMonitor? desktop;
    private int monitorCount;
    private long desktopReadMs;

    internal ScreenControlInjector(Func<SharedMonitor?> sharedMonitor, Func<bool> limitedAccess)
    {
        this.sharedMonitor = sharedMonitor;
        this.limitedAccess = limitedAccess;
        sink = OnDelivery;
        silenceTimer = new Timer(_ => ReleaseSilentViewers(), null, 250, 250);
    }

    /// The function pointer the core calls (`omni_screen_control_set_sink`). Valid while this lives.
    internal IntPtr SinkPointer => Marshal.GetFunctionPointerForDelegate(sink);

    /// For the call diagnostics: batches injected / refused (no shared monitor) / releases, and where
    /// the pointer was last put.
    internal string Diagnostics
    {
        get
        {
            lock (sync)
            {
                string pointer = lastPointer is { } p ? $"{p.X},{p.Y}" : "none";
                // Where the pointer is mapped: the shared monitor, the desktop around it (and the
                // system's own idea of it, to see the two disagree), how many monitors look alike.
                static string Rect(SharedMonitor? r) => r is { } m ? $"{m.Left},{m.Top} {m.Width}x{m.Height}" : "none";
                string metrics = $"{GetSystemMetrics(SmXVirtualScreen)},{GetSystemMetrics(SmYVirtualScreen)} " +
                                 $"{GetSystemMetrics(SmCxVirtualScreen)}x{GetSystemMetrics(SmCyVirtualScreen)}";
                return $"injected={injectedBatches} refused={refusedBatches} yielded={yieldedBatches} releases={releases} kept_from_omni={protectedEvents} " +
                       $"past_admin={stepsPastAdmin} past_admin_failed={failedStepsPastAdmin} " +
                       $"guard={(localInput.IsArmed ? "armed" : "off")} pointer={pointer} monitor={Rect(lastMonitor)} " +
                       $"desktop={Rect(desktop)} monitors={monitorCount} metrics={metrics} " +
                       $"lookalikes={ScreenShareCaptureSource.LastMatches}";
            }
        }
    }

    /// Remote input was kept from Omni's own windows a moment ago: the controller is told why.
    internal bool RecentlyKeptFromOmni => Environment.TickCount64 - protectedAtMs < 4_000; // long enough to read the notice

    /// The person at this computer is using it right now (their hand wins; remote input waits).
    internal bool OwnerHandActive => localInput.IsArmed && localInput.ShouldYield(Environment.TickCount64);

    /// Let go of everything every viewer holds (sharing stopped, control withdrawn, call over).
    internal void ReleaseAll()
    {
        lock (sync)
        {
            foreach (string viewer in held.Keys.ToList())
            {
                ReleaseUnsafe(viewer);
            }
        }
    }

    public void Dispose()
    {
        silenceTimer.Dispose();
        ReleaseAll();
        localInput.Dispose();
    }

    [UnmanagedFunctionPointer(CallingConvention.Cdecl)]
    private delegate void NativeSink(IntPtr context, IntPtr json, UIntPtr length);

    private void OnDelivery(IntPtr context, IntPtr json, UIntPtr length)
    {
        try
        {
            string text = Marshal.PtrToStringUTF8(json, checked((int)length.ToUInt64())) ?? string.Empty;
            ScreenControlDelivery? delivery =
                JsonSerializer.Deserialize(text, OmniJsonSerializerContext.Default.ScreenControlDelivery);
            if (delivery is not null)
            {
                Apply(delivery);
            }
        }
        catch (Exception)
        {
            // Called from the core's mesh pump: an exception must not cross back into Rust. A batch
            // that cannot be read is dropped; the next one carries the same events again.
        }
    }

    private void Apply(ScreenControlDelivery delivery)
    {
        lock (sync)
        {
            if (delivery.Release)
            {
                ReleaseUnsafe(delivery.Viewer);
            }

            SharedMonitor? monitor = sharedMonitor();
            if (monitor is null)
            {
                // Only a whole shared monitor is ever controlled; a window share or no share is not.
                refusedBatches++;
                ReleaseUnsafe(delivery.Viewer);
                return;
            }

            long now = Environment.TickCount64;
            lastDeliveryMs = now;
            localInput.Arm();
            if (localInput.ShouldYield(now))
            {
                // The person at this computer is using it: their hand wins, the remote one waits.
                yieldedBatches++;
                ReleaseUnsafe(delivery.Viewer);
                return;
            }

            Held state = held.TryGetValue(delivery.Viewer, out Held? existing) ? existing : held[delivery.Viewer] = new Held();
            state.LastSeenMs = Environment.TickCount64;
            if (delivery.Pointer is [ushort x, ushort y])
            {
                MovePointer(monitor, x, y);
            }

            foreach (ScreenInputEventDto input in delivery.Events)
            {
                Inject(state, input);
            }

            injectedBatches++;
        }
    }

    private void MovePointer(SharedMonitor monitor, ushort x, ushort y)
    {
        int px = monitor.Left + (int)((long)x * Math.Max(monitor.Width - 1, 0) / 65535);
        int py = monitor.Top + (int)((long)y * Math.Max(monitor.Height - 1, 0) / 65535);
        PutPointer(monitor, px, py);
    }

    private void PutPointer(SharedMonitor monitor, int px, int py)
    {
        // The desktop from the monitors' own rectangles, not GetSystemMetrics: one source for both
        // (owner, 2026-10-30: on a PC with two screens the pointer landed right of the viewer's).
        // Read again at most once a second — a monitor plugged in mid-share moves the desktop.
        long now = Environment.TickCount64;
        if (desktop is null || now - desktopReadMs > 1_000)
        {
            (desktop, monitorCount) = ScreenShareCaptureSource.VirtualDesktop();
            desktopReadMs = now;
        }

        SharedMonitor desk = desktop.Width > 0 ? desktop : monitor;
        Send(Mouse(ToAbsolute(px - desk.Left, desk.Width), ToAbsolute(py - desk.Top, desk.Height), 0, MouseMove | MouseAbsolute | MouseVirtualDesk));
        lastPointer = (px, py);
        lastMonitor = monitor;
    }

    /// A pixel `offset` across a desktop `span` pixels wide → SendInput's 0..65535. Windows puts an
    /// absolute value n at pixel ⌊n·span/65536⌋, so the value is rounded up to land on `offset` itself
    /// (the old ·65535/(span−1) drifted a pixel off towards the far edge).
    internal static int ToAbsolute(int offset, int span) =>
        span <= 0 ? 0 : (int)Math.Clamp(((long)offset * 65536 + span - 1) / span, 0, 65535);

    /// Limited access and the event would reach Omni: dropped, and remembered for the notice. A
    /// release is never dropped when its press went through — nothing may stay held.
    private bool KeptFromOmni(bool reachesOmni)
    {
        if (!reachesOmni || !limitedAccess())
        {
            return false;
        }

        protectedAtMs = Environment.TickCount64;
        protectedEvents++;
        return true;
    }

    private bool PointerOverOmni() =>
        lastPointer is { } at ? OmniWindowGuard.IsOmniAt(at.X, at.Y) : false;

    private void Inject(Held state, ScreenInputEventDto input)
    {
        switch (input.Kind)
        {
            case "button" when input.Button is { } button && input.Down is { } down:
                if (ButtonFlags(button, down) is not { } flags)
                {
                    return;
                }

                if (down ? KeptFromOmni(PointerOverOmni()) : !state.Buttons.Contains(button))
                {
                    return; // a press on Omni, or the release of one that was dropped
                }

                if (down)
                {
                    StepPastAdminWindow();
                }

                Send(Mouse(0, 0, ButtonData(button), flags));
                if (down)
                {
                    state.Buttons.Add(button);
                }
                else
                {
                    state.Buttons.Remove(button);
                }

                break;
            case "wheel":
                if (KeptFromOmni(PointerOverOmni()))
                {
                    return;
                }

                if (input.Dy is { } dy && dy != 0)
                {
                    Send(Mouse(0, 0, unchecked((uint)(int)dy), MouseWheel));
                }

                if (input.Dx is { } dx && dx != 0)
                {
                    Send(Mouse(0, 0, unchecked((uint)(int)dx), MouseHWheel));
                }

                break;
            case "key" when input.Vk is { } vk && input.Down is { } keyDown:
                var key = new HeldKey(vk, input.Scan ?? 0, input.Extended ?? false);
                if (keyDown ? KeptFromOmni(OmniWindowGuard.IsOmniInFront()) : !state.Keys.Contains(key))
                {
                    return; // a key to Omni in front, or the release of one that was dropped
                }

                Send(Key(key, keyDown));
                if (keyDown)
                {
                    state.Keys.Add(key);
                }
                else
                {
                    state.Keys.Remove(key);
                }

                break;
        }
    }

    /// A press beside an administrator's window: that window is taken from the front first, and the
    /// pointer, whose moves were dropped too, put where the viewer has it.
    private void StepPastAdminWindow()
    {
        if (lastPointer is not { } at || lastMonitor is not { } monitor || !PastAdminWindow.Blocks(at.X, at.Y))
        {
            return;
        }

        if (PastAdminWindow.StepOut())
        {
            stepsPastAdmin++;
            PutPointer(monitor, at.X, at.Y);
        }
        else
        {
            failedStepsPastAdmin++;
        }
    }

    private void ReleaseSilentViewers()
    {
        bool idle;
        lock (sync)
        {
            idle = Environment.TickCount64 - lastDeliveryMs > GuardIdleMs;
        }

        if (idle && localInput.IsArmed)
        {
            localInput.Disarm(); // nobody controls: the global hooks come off
        }

        lock (sync)
        {
            long now = Environment.TickCount64;
            foreach ((string viewer, Held state) in held.ToList())
            {
                if (now - state.LastSeenMs > SilenceReleaseMs && (state.Keys.Count > 0 || state.Buttons.Count > 0))
                {
                    ReleaseUnsafe(viewer);
                }
            }
        }
    }

    private void ReleaseUnsafe(string viewer)
    {
        if (!held.Remove(viewer, out Held? state) || (state.Keys.Count == 0 && state.Buttons.Count == 0))
        {
            return;
        }

        foreach (HeldKey key in state.Keys)
        {
            Send(Key(key, down: false));
        }

        foreach (string button in state.Buttons)
        {
            if (ButtonFlags(button, down: false) is { } flags)
            {
                Send(Mouse(0, 0, ButtonData(button), flags));
            }
        }

        releases++;
    }

    private sealed class Held
    {
        public long LastSeenMs = Environment.TickCount64;
        public readonly HashSet<HeldKey> Keys = new();
        public readonly HashSet<string> Buttons = new(StringComparer.Ordinal);
    }

    private readonly record struct HeldKey(ushort Vk, ushort Scan, bool Extended);

    private static uint? ButtonFlags(string button, bool down) => button switch
    {
        "left" => down ? 0x0002u : 0x0004u,
        "right" => down ? 0x0008u : 0x0010u,
        "middle" => down ? 0x0020u : 0x0040u,
        "x1" or "x2" => down ? 0x0080u : 0x0100u,
        _ => null,
    };

    private static uint ButtonData(string button) => button switch
    {
        "x1" => 1u,
        "x2" => 2u,
        _ => 0u,
    };

    private static Input Mouse(int dx, int dy, uint data, uint flags) => new()
    {
        Type = InputMouse,
        Union = new InputUnion { Mouse = new MouseInput { Dx = dx, Dy = dy, MouseData = data, Flags = flags } },
    };

    private static Input Key(HeldKey key, bool down)
    {
        (ushort vk, ushort scan, uint flags) = KeyInput(key.Vk, key.Scan, key.Extended, down);
        return new Input
        {
            Type = InputKeyboard,
            Union = new InputUnion { Keyboard = new KeybdInput { Vk = vk, Scan = scan, Flags = flags } },
        };
    }

    /// A key as SendInput takes it: a character of its own (VK_PACKET, the UTF-16 unit in the scan code —
    /// how a phone types, whatever layout is on here); by scan code when there is one (the physical key;
    /// our layout picks the character); by virtual key otherwise.
    internal static (ushort Vk, ushort Scan, uint Flags) KeyInput(ushort vk, ushort scan, bool extended, bool down)
    {
        uint up = down ? 0 : KeyUp;
        if (vk == VkPacket)
        {
            return (0, scan, KeyUnicode | up);
        }

        uint flags = (extended ? KeyExtended : 0) | up;
        return scan != 0 ? ((ushort)0, scan, flags | KeyScanCode) : (vk, (ushort)0, flags);
    }

    private static void Send(Input input)
    {
        Input[] inputs = { input };
        _ = SendInput(1, inputs, Marshal.SizeOf<Input>());
    }

    private const uint InputMouse = 0;
    private const uint InputKeyboard = 1;
    private const uint MouseMove = 0x0001;
    private const uint MouseWheel = 0x0800;
    private const uint MouseHWheel = 0x1000;
    private const uint MouseVirtualDesk = 0x4000;
    private const uint MouseAbsolute = 0x8000;
    private const uint KeyExtended = 0x0001;
    private const uint KeyUp = 0x0002;
    private const uint KeyUnicode = 0x0004;
    private const uint KeyScanCode = 0x0008;
    private const ushort VkPacket = 0xE7;
    private const int SmXVirtualScreen = 76;
    private const int SmYVirtualScreen = 77;
    private const int SmCxVirtualScreen = 78;
    private const int SmCyVirtualScreen = 79;

    [StructLayout(LayoutKind.Sequential)]
    private struct Input
    {
        public uint Type;
        public InputUnion Union;
    }

    [StructLayout(LayoutKind.Explicit)]
    private struct InputUnion
    {
        [FieldOffset(0)] public MouseInput Mouse;
        [FieldOffset(0)] public KeybdInput Keyboard;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct MouseInput
    {
        public int Dx;
        public int Dy;
        public uint MouseData;
        public uint Flags;
        public uint Time;
        public IntPtr ExtraInfo;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct KeybdInput
    {
        public ushort Vk;
        public ushort Scan;
        public uint Flags;
        public uint Time;
        public IntPtr ExtraInfo;
    }

    [DllImport("user32.dll", SetLastError = true)]
    private static extern uint SendInput(uint count, Input[] inputs, int size);

    [DllImport("user32.dll")]
    private static extern int GetSystemMetrics(int index);
}
