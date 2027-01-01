using System.Text.Json;
using System.Text.Json.Serialization;

namespace Omni.Windows.App.Core;

internal sealed partial class RustBridge
{
    private const string UpdatePlatform = "windows-x64";

    /// The newer release, or null. Waits for the network.
    public UpdateOffer? CheckForUpdate()
    {
        string request = JsonSerializer.Serialize(
            new UpdateCheckRequest(UpdatePlatform, AppUpdate.CurrentVersion, Loc.Current),
            OmniJsonSerializerContext.Default.UpdateCheckRequest);
        string payload = CallRawNoHandle(() => NativeMethods.omni_update_check(request), "update_check");
        ThrowIfRustError(payload, "update_check");
        return payload.Trim() == "null" ? null : JsonSerializer.Deserialize(payload, OmniJsonSerializerContext.Default.UpdateOffer);
    }

    /// Brings the file of the release the last check found, checked against its signature. Waits for the network.
    public void FetchUpdate(string to) => UpdateFile(to, hereOnly: false);

    /// Throws unless the file there is whole and the signed one.
    public void CheckUpdateFile(string file) => UpdateFile(file, hereOnly: true);

    private void UpdateFile(string to, bool hereOnly)
        => CallNoHandle(
            () => NativeMethods.omni_update_fetch(JsonSerializer.Serialize(new UpdateFetchRequest(to, hereOnly), OmniJsonSerializerContext.Default.UpdateFetchRequest)),
            "update_fetch");

    internal sealed record UpdateCheckRequest(
        [property: JsonPropertyName("platform")] string Platform,
        [property: JsonPropertyName("current")] string Current,
        [property: JsonPropertyName("language")] string Language);

    internal sealed record UpdateFetchRequest(
        [property: JsonPropertyName("to")] string To,
        [property: JsonPropertyName("here_only")] bool HereOnly);
}
