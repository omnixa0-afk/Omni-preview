using System.Text;
using Omni.Windows.App.Core;

namespace Omni.Windows.App.Features.Calls;

/// <summary>
/// Settings → Calls → «Кодек»: a CEILING, not an order (docs/decisions/per-pair-video-codec-selection.md
/// §3) — codecs above it are not used for what this machine sends or receives; below it the core
/// still picks per direction.
/// </summary>
internal enum CallVideoCodecPreference
{
    Auto,
    UpToH265,
    H264,
}

/// <summary>
/// Одна строка меню разрешения у отправителя. Обе стороны чётные — этого требует H.264, и
/// нечётная сторона роняет создание сессии, а не отдельный кадр.
/// </summary>
internal readonly record struct CallVideoResolutionOption(int Width, int Height)
{
    internal static CallVideoResolutionOption Even(int width, int height)
        => new(width - (width % 2), height - (height % 2));

    internal string DisplayName => $"{Height}p ({Width}x{Height})";
}

/// <summary>
/// Settings → Calls → «Трафик видео»: scales the bitrate CEILING of both directions of a call — the
/// congestion controller still sets the rate below it. Travels as <c>bitrate_level</c>; Economy on
/// either end wins, Max on either end asks for more (RealtimeVideoBitrateLevel::percent_for_pair).
/// Persisted per device in device-preferences.json (key "callVideoBitrate").
/// </summary>
internal enum CallVideoBitratePreference
{
    Economy,
    Auto,
    Max,
}

/// The most the camera and the screen are sent at; a slower camera gives what it can.
internal enum CallVideoFrameRatePreference
{
    Fps30,
    Fps60,
}

internal readonly record struct CallVideoPreferenceSnapshot(
    CallVideoCodecPreference Codec,
    CallVideoResolutionOption Resolution,
    CallVideoFrameRatePreference FrameRate);

internal static class CallVideoPreferences
{
    internal const string CapturePixelFormatNv12 = "nv12";
    internal const string CapturePixelFormatBgra = "bgra";

    internal const int DefaultTargetFps = 30;
    // Разрешение по умолчанию — 720p, и это ПРЕДЛОЖЕНИЕ, а не потолок: отправитель выбирает сам,
    // вплоть до максимума своей камеры или экрана (см. BuildResolutionOptions).
    internal const int DefaultPreferredCaptureWidth = 1280;
    internal const int DefaultPreferredCaptureHeight = 720;
    /// The largest side a negotiated format may have (hardware encoders top out at 4096).
    internal const int MaxVideoSide = 4096;

    /// A shared screen goes in its own size by default, but not above this height: past 1440p text
    /// stays sharp while the bits per frame double (docs/decisions/per-direction-video-format.md).
    internal const int DefaultMaxScreenHeight = 1440;

    /// Высота ступени, которую предлагаем по умолчанию, если источник её вытягивает.
    internal const int DefaultResolutionHeight = 720;

    /// Ступени, которые показываем в меню. Это ПРЕДЛОЖЕНИЯ, а не ограничения: всё, что выше
    /// максимума источника, отбрасывается, а сам максимум добавляется отдельной верхней строкой,
    /// даже если он не совпадает ни с одной ступенью (нестандартные матрицы и мониторы).
    private static readonly int[] OfferedResolutionHeights = [2160, 1440, 1080, 720, 540, 480, 360, 240];

    /// <summary>
    /// Что отправитель может выбрать для ЭТОГО источника. Список строится от реальных
    /// возможностей: у камеры — от её профилей, у экрана — от размера монитора.
    ///
    /// Пропорции берутся у источника, обе стороны остаются чётными (H.264 их требует, а
    /// нечётная сторона роняет кодировщик на этапе создания сессии, а не на кадре).
    /// </summary>
    internal static IReadOnlyList<CallVideoResolutionOption> BuildResolutionOptions(
        int sourceWidth,
        int sourceHeight)
    {
        if (sourceWidth <= 0 || sourceHeight <= 0)
        {
            return [];
        }

        List<CallVideoResolutionOption> options = [CallVideoResolutionOption.Even(sourceWidth, sourceHeight)];
        foreach (int height in OfferedResolutionHeights)
        {
            if (height >= sourceHeight)
            {
                continue;
            }

            int width = (int)Math.Round((double)sourceWidth * height / sourceHeight);
            CallVideoResolutionOption option = CallVideoResolutionOption.Even(width, height);
            if (option.Width <= 0 || option.Height <= 0 || options.Contains(option))
            {
                continue;
            }

            options.Add(option);
        }

        return options;
    }

    /// <summary>
    /// Выбор по умолчанию: 720p, а если источник столько не даёт — его максимум. Именно так это
    /// и просили: «базово 720p, если максимальное конечно не меньше».
    /// </summary>
    internal static CallVideoResolutionOption DefaultResolution(
        IReadOnlyList<CallVideoResolutionOption> options)
    {
        if (options.Count == 0)
        {
            return CallVideoResolutionOption.Even(
                DefaultPreferredCaptureWidth,
                DefaultPreferredCaptureHeight);
        }

        CallVideoResolutionOption? best = null;
        foreach (CallVideoResolutionOption option in options)
        {
            if (option.Height > DefaultResolutionHeight)
            {
                continue;
            }

            if (best is null || option.Height > best.Value.Height)
            {
                best = option;
            }
        }

        // Ни одна ступень не влезла в 720p — значит источник мельче любой из них, и его максимум
        // (первая строка списка) и есть лучшее, что мы можем предложить.
        return best ?? options[0];
    }

    /// <summary>
    /// Размер демонстрации экрана по умолчанию: родной размер источника, но не выше 1440p.
    /// <paramref name="options"/> — от <see cref="BuildResolutionOptions"/>, первая строка — родной размер.
    /// </summary>
    internal static CallVideoResolutionOption DefaultScreenResolution(
        IReadOnlyList<CallVideoResolutionOption> options)
    {
        foreach (CallVideoResolutionOption option in options)
        {
            if (option.Height <= DefaultMaxScreenHeight)
            {
                return option;
            }
        }

        return options.Count > 0
            ? options[^1]
            : CallVideoResolutionOption.Even(DefaultPreferredCaptureWidth, DefaultPreferredCaptureHeight);
    }

    /// <summary>
    /// The size a new share starts at: the one asked for; else the size last picked from the screen
    /// button's menu, when this source has it; else the source's own size up to 1440p.
    /// <paramref name="lastPicked"/> is a size somebody PICKED, never one a share merely ran at: an
    /// automatic choice is not a preference. Remembering those made one 1280x720 source (a 720p
    /// window, the test pattern) pin every later share of a 1080p monitor at 720p, because 720p is
    /// one of that monitor's rungs.
    /// </summary>
    internal static CallVideoResolutionOption ScreenShareStartResolution(
        IReadOnlyList<CallVideoResolutionOption> options,
        CallVideoResolutionOption? requested,
        CallVideoResolutionOption? lastPicked)
        => requested
           ?? (lastPicked is { } picked && options.Contains(picked)
               ? picked
               : DefaultScreenResolution(options));

    internal static string FormatBitratePreference(CallVideoBitratePreference preference)
        => preference switch
        {
            CallVideoBitratePreference.Economy => "economy",
            CallVideoBitratePreference.Auto => "auto",
            CallVideoBitratePreference.Max => "max",
            _ => throw new ArgumentOutOfRangeException(nameof(preference), preference, null),
        };

    internal static CallVideoBitratePreference ParseBitratePreference(string? value)
        => value?.Trim().ToLowerInvariant() switch
        {
            "economy" => CallVideoBitratePreference.Economy,
            "max" => CallVideoBitratePreference.Max,
            _ => CallVideoBitratePreference.Auto,
        };

    /// <summary>
    /// Whether this machine can be a video SOURCE for the requested profile. The
    /// camera button is gated on this, so a machine that cannot capture shows a
    /// disabled button with a reason instead of one that fails when pressed.
    /// </summary>
    internal static bool CanCaptureVideo(
        CallVideoResolutionOption resolution,
        CallVideoCaptureProbeResult captureProbe)
        => captureProbe.Formats.Any(format =>
            format.Width >= resolution.Width &&
            format.Height >= resolution.Height &&
            format.Fps >= 1);

    internal static string FormatPreferences(CallVideoPreferenceSnapshot preferences)
        => $"preferences={FormatCodecPreference(preferences.Codec)}/{FormatQualityPreference(preferences.Resolution)}/{FormatFrameRatePreference(preferences.FrameRate)}";

    internal static string FormatCodecPreference(CallVideoCodecPreference preference)
        => preference switch
        {
            CallVideoCodecPreference.Auto => "auto",
            CallVideoCodecPreference.UpToH265 => "up_to_h265",
            CallVideoCodecPreference.H264 => "h264",
            _ => throw new ArgumentOutOfRangeException(nameof(preference), preference, null),
        };

    private static string FormatQualityPreference(CallVideoResolutionOption resolution)
        => $"{resolution.Height}p";

    internal static CallVideoCodecPreference ParseCodecPreference(string? value)
        => value switch
        {
            "up_to_h265" => CallVideoCodecPreference.UpToH265,
            "h264" => CallVideoCodecPreference.H264,
            _ => CallVideoCodecPreference.Auto,
        };

    internal static CallVideoFrameRatePreference ParseFrameRatePreference(string? value)
        => value == "60fps" ? CallVideoFrameRatePreference.Fps60 : CallVideoFrameRatePreference.Fps30;

    internal static string FormatFrameRatePreference(CallVideoFrameRatePreference preference)
        => preference switch
        {
            CallVideoFrameRatePreference.Fps30 => "30fps",
            CallVideoFrameRatePreference.Fps60 => "60fps",
            _ => throw new ArgumentOutOfRangeException(nameof(preference), preference, null),
        };
}
