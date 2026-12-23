using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Reflection;
using System.Threading.Tasks;
using Omni.Windows.App.Core;
using Windows.Devices.Enumeration;
using Windows.Media.Core;
using Windows.Media.Devices;
using Windows.Media.Playback;
using Windows.Storage.Streams;

namespace Omni.Windows.App.Features.Notifications;

/// <summary>
/// The sounds built into Omni (docs/decisions/notifications.md «Звуки»): message sounds, incoming-call
/// ringtones and outgoing-call tones, each an embedded mp3 (<c>Assets/Sounds</c>). Any sound may be
/// chosen for any place; the kind only orders the lists. One player for a short sound, one for a
/// ringtone played in a loop until stopped.
/// </summary>
internal static class NotificationSounds
{
    internal enum SoundKind { Message, Incoming, Outgoing }

    /// <summary>A sound: its id is its file (`message-barkhat`, `incoming-puls`), unique across kinds.</summary>
    /// <param name="Key">The Russian name (Loc.N); <see cref="Name"/> is it in the language shown.</param>
    internal sealed record Sound(string Id, string Key, SoundKind Kind)
    {
        internal string Name => Loc.T(Key);
    }

    /// What the core stores for «Без звука».
    internal const string None = "none";

    private static readonly (string File, string Name)[] Messages =
    {
        ("puzyrek", Loc.N("Пузырёк")), ("kaplya", Loc.N("Капля")), ("farfor", Loc.N("Фарфор")), ("kivok", Loc.N("Кивок")), ("shelk", Loc.N("Шёлк")),
        ("bambuk", Loc.N("Бамбук")), ("svet", Loc.N("Свет")), ("barkhat", Loc.N("Бархат")), ("iskra", Loc.N("Искра")), ("vydokh", Loc.N("Выдох")),
    };

    private static readonly (string File, string Name)[] Rings =
    {
        ("puls", Loc.N("Пульс")), ("rosa", Loc.N("Роса")), ("fetr", Loc.N("Фетр")), ("orbita", Loc.N("Орбита")), ("priliv", Loc.N("Прилив")),
        ("bambuk", Loc.N("Бамбук")), ("oreol", Loc.N("Ореол")), ("barkhat", Loc.N("Бархат")), ("prizma", Loc.N("Призма")), ("ekho", Loc.N("Эхо")),
    };

    /// Every sound, in the pickers' order.
    internal static readonly IReadOnlyList<Sound> All =
        Messages.Select(sound => new Sound($"message-{sound.File}", sound.Name, SoundKind.Message))
            .Concat(Rings.Select(sound => new Sound($"incoming-{sound.File}", sound.Name, SoundKind.Incoming)))
            .Concat(Rings.Select(sound => new Sound($"outgoing-{sound.File}", sound.Name, SoundKind.Outgoing)))
            .ToList();

    /// <summary>The sounds for one place: its own kind first, then the others (any sound fits anywhere).</summary>
    internal static IEnumerable<Sound> For(SoundKind kind)
        => All.Where(sound => sound.Kind == kind).Concat(All.Where(sound => sound.Kind != kind));

    /// <summary>A sound's name in a list of mixed kinds: «Пульс (входящий)».</summary>
    internal static string Label(Sound sound, SoundKind place)
        => sound.Kind == place ? sound.Name : sound.Kind switch
        {
            SoundKind.Message => Loc.F("{0} (уведомление)", sound.Name),
            SoundKind.Incoming => Loc.F("{0} (входящий)", sound.Name),
            _ => Loc.F("{0} (исходящий)", sound.Name),
        };

    internal static Sound? Find(string? id) => All.FirstOrDefault(sound => sound.Id == id);

    // Sounds read from the assembly, by id (each a few hundred KB; only the ones played).
    private static readonly Dictionary<string, byte[]> Loaded = new(StringComparer.Ordinal);

    private static MediaPlayer? shortPlayer;
    private static MediaPlayer? loopPlayer;
    private static string? loopKey;

    /// <summary>
    /// The speaker a call plays on (Omni's sound settings; null = Windows' default), read when a
    /// ringtone starts. The ringtone goes there too: left to Windows, a <c>Communications</c> player
    /// goes to the default COMMUNICATIONS device, which may be another one — a monitor's speakers —
    /// and the call rang in silence while the talk itself was heard (stand, 2026-12-17). The call's
    /// own playback had the same fault and was fixed in the native module (eConsole, not
    /// eCommunications).
    /// </summary>
    internal static Func<string?>? CallSpeakerId { get; set; }

    // DEVINTERFACE_AUDIO_RENDER: an MMDevice endpoint id inside a device-interface id is the form
    // DeviceInformation takes for an audio endpoint.
    private const string AudioRenderInterface = "{e6327cad-dcec-4949-ae8a-991e976a79d2}";

    /// Play a short sound once (a message). A new one cuts the one before.
    internal static void Play(string? id)
    {
        if (id is null or None || Open(id) is not { } source)
        {
            return;
        }
        shortPlayer?.Dispose();
        shortPlayer = new MediaPlayer { AudioCategory = MediaPlayerAudioCategory.Alerts, Source = source };
        shortPlayer.Play();
    }

    /// Play a ringtone in a loop until <see cref="StopLoop"/>; the same one again keeps playing.
    internal static void PlayLoop(string? id)
    {
        string? key = id;
        if (loopKey == key)
        {
            return;
        }
        StopLoop();
        if (id is null or None || Open(id) is not { } source)
        {
            return;
        }
        loopKey = key;
        // No source yet: the speaker is set first. Set on a player whose source is already opening,
        // it failed (MF_E_INVALIDREQUEST) and the call rang in silence (stand, 2026-12-17).
        loopPlayer = new MediaPlayer
        {
            AudioCategory = MediaPlayerAudioCategory.Communications,
            IsLoopingEnabled = true,
        };
        _ = PlayOnCallSpeakerAsync(loopPlayer, source);
    }

    // Runs on the UI thread (UpdateCallSurfaces), so the continuation sees loopPlayer as it is then.
    private static async Task PlayOnCallSpeakerAsync(MediaPlayer player, MediaSource source)
    {
        DeviceInformation? speaker = await FindCallSpeakerAsync();
        if (!ReferenceEquals(player, loopPlayer))
        {
            source.Dispose();
            return; // stopped or replaced while the speaker was looked up: the player is disposed
        }
        if (speaker is not null)
        {
            try
            {
                player.AudioDevice = speaker;
            }
            catch (Exception error)
            {
                // Better a ringtone on Windows' own choice than none.
                AppTrace.Write("notify/sound", $"ringtone speaker {speaker.Id}: {error.Message}");
            }
        }
        player.Source = source;
        player.Play();
    }

    private static async Task<DeviceInformation?> FindCallSpeakerAsync()
    {
        string? chosen = CallSpeakerId?.Invoke();
        if (!string.IsNullOrEmpty(chosen)
            && await TryDeviceAsync($@"\\?\SWD#MMDEVAPI#{chosen}#{AudioRenderInterface}") is { } device)
        {
            return device;
        }
        // Nothing chosen, or the chosen one is gone (unplugged): Windows' default speaker — the
        // ordinary one, as the call plays on, not the communications one.
        string? ordinary;
        try
        {
            ordinary = MediaDevice.GetDefaultAudioRenderId(AudioDeviceRole.Default);
        }
        catch (Exception error)
        {
            AppTrace.Write("notify/sound", $"no default speaker: {error.Message}");
            return null;
        }
        return await TryDeviceAsync(ordinary);
    }

    private static async Task<DeviceInformation?> TryDeviceAsync(string? id)
    {
        if (string.IsNullOrEmpty(id))
        {
            return null;
        }
        try
        {
            return await DeviceInformation.CreateFromIdAsync(id);
        }
        catch (Exception error)
        {
            AppTrace.Write("notify/sound", $"no speaker {id}: {error.Message}");
            return null;
        }
    }

    internal static void StopLoop()
    {
        loopKey = null;
        loopPlayer?.Dispose();
        loopPlayer = null;
    }

    private static MediaSource? Open(string id)
    {
        if (Find(id) is not { } sound)
        {
            return null;
        }
        // The resource is read into memory once and handed to the player as a .NET stream: nothing is
        // written to a WinRT stream here. Writing one synchronously on the UI thread waited for itself and
        // hung the window on the first message sound (live, 2026-12-13).
        if (!Loaded.TryGetValue(sound.Id, out byte[]? bytes))
        {
            using Stream? resource = Assembly.GetExecutingAssembly().GetManifestResourceStream($"Omni.Windows.App.Sounds.{sound.Id}.mp3");
            if (resource is null)
            {
                AppTrace.Write("notify/sound", $"no resource for {sound.Id}");
                return null;
            }
            using MemoryStream copy = new();
            resource.CopyTo(copy);
            bytes = copy.ToArray();
            Loaded[sound.Id] = bytes;
        }
        return MediaSource.CreateFromStream(new MemoryStream(bytes, writable: false).AsRandomAccessStream(), "audio/mpeg");
    }
}
