using Omni.Windows.App.Features.Calls;
using Xunit;

namespace Omni.Windows.App.Tests;

/// The codec probe is kept between runs under a key of what it depends on (adapters + drivers +
/// registered MFTs + ABI, the library's hash, the Windows build). These pin when a stored proof is
/// used and when the probe has to run again.
public sealed class NativeWebRtcMediaStoredProofTests
{
    private const string Probe = """{"native_session_scaffold":true,"verified_encoders":{"h264":["NVIDIA H.264 Encoder MFT"],"h265":["NVIDIA HEVC Encoder MFT","Intel HEVC"]}}""";
    private static readonly DateTimeOffset StoredAt = new(2026, 11, 29, 12, 0, 0, TimeSpan.Zero);

    private static string Key(string driver = "32.0.15.6094")
        => NativeWebRtcMediaProbe.BuildStoredProofKey(
            $$"""{"abi":25,"adapters":[{"vendor":4318,"driver":"{{driver}}"}],"mfts":["enc:h264:NVIDIA H.264 Encoder MFT"]}""",
            "AB12",
            "Microsoft Windows NT 10.0.26200.0");

    [Fact]
    public void A_proof_stored_under_the_same_key_is_used_and_reports_its_age()
    {
        string stored = NativeWebRtcMediaProbe.SerializeStoredProof(Key(), Probe, StoredAt);

        Assert.True(NativeWebRtcMediaProbe.TryMatchStoredProof(
            stored, Key(), StoredAt.AddHours(5), out string probe, out TimeSpan age));
        Assert.Equal(Probe, probe);
        Assert.Equal(TimeSpan.FromHours(5), age);
    }

    [Fact]
    public void A_driver_update_changes_the_key_and_the_probe_runs_again()
    {
        string stored = NativeWebRtcMediaProbe.SerializeStoredProof(Key(), Probe, StoredAt);

        Assert.False(NativeWebRtcMediaProbe.TryMatchStoredProof(
            stored, Key(driver: "32.0.15.7000"), StoredAt.AddMinutes(1), out _, out _));
    }

    [Fact]
    public void A_proof_older_than_the_limit_is_taken_again_but_one_just_inside_is_kept()
    {
        string stored = NativeWebRtcMediaProbe.SerializeStoredProof(Key(), Probe, StoredAt);
        TimeSpan limit = NativeWebRtcMediaProbe.StoredProofMaxAge;

        Assert.True(NativeWebRtcMediaProbe.TryMatchStoredProof(
            stored, Key(), StoredAt + limit - TimeSpan.FromMinutes(1), out _, out _));
        Assert.False(NativeWebRtcMediaProbe.TryMatchStoredProof(
            stored, Key(), StoredAt + limit + TimeSpan.FromMinutes(1), out _, out _));
    }

    [Fact]
    public void A_proof_from_the_future_is_not_trusted()
    {
        // A clock set back after storing must not stretch the proof's life.
        string stored = NativeWebRtcMediaProbe.SerializeStoredProof(Key(), Probe, StoredAt);

        Assert.False(NativeWebRtcMediaProbe.TryMatchStoredProof(
            stored, Key(), StoredAt.AddHours(-1), out _, out _));
    }

    [Theory]
    [InlineData("")]
    [InlineData("not json")]
    [InlineData("[]")]
    [InlineData("""{"key":"x"}""")]
    [InlineData("""{"key":5,"stored_at_unix_ms":1,"probe":"{}"}""")]
    public void A_damaged_file_is_no_stored_proof_rather_than_an_error(string stored)
    {
        Assert.False(NativeWebRtcMediaProbe.TryMatchStoredProof(stored, Key(), StoredAt, out _, out _));
    }

    [Fact]
    public void Only_a_proof_that_found_a_working_codec_is_stored()
    {
        Assert.True(NativeWebRtcMediaProbe.IsWorthStoring(Probe));
        // A GPU busy at probe time must not keep the machine on "no video" for days.
        Assert.False(NativeWebRtcMediaProbe.IsWorthStoring("""{"native_session_scaffold":false}"""));
        Assert.False(NativeWebRtcMediaProbe.IsWorthStoring("""{"available":true}"""));
        Assert.False(NativeWebRtcMediaProbe.IsWorthStoring("garbage"));
    }

    [Fact]
    public void The_verified_encoders_of_a_stored_proof_are_handed_back_by_codec()
    {
        IReadOnlyList<(string Codec, string Encoder)> verified = NativeWebRtcMediaProbe.ReadVerifiedEncoders(Probe);

        Assert.Equal(
            [("h264", "NVIDIA H.264 Encoder MFT"), ("h265", "NVIDIA HEVC Encoder MFT"), ("h265", "Intel HEVC")],
            verified);
        Assert.Empty(NativeWebRtcMediaProbe.ReadVerifiedEncoders("""{"verified_encoders":{"av1":[""]}}"""));
        Assert.Empty(NativeWebRtcMediaProbe.ReadVerifiedEncoders("""{}"""));
    }
}
