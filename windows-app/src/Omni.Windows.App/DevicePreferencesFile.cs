using System.IO;
using System.Text.Json;
using System.Text.Json.Nodes;

namespace Omni.Windows.App;

/// <summary>
/// The device's preferences: one small JSON file, one key per choice. A file that could not be READ is not
/// written over: an antivirus holding it for a moment used to cost every other choice in it.
/// </summary>
internal static class DevicePreferencesFile
{
    private const int Attempts = 5;
    private static readonly TimeSpan BetweenAttempts = TimeSpan.FromMilliseconds(40);

    /// <summary>Empty when there is no file, or what is in it is not JSON (nothing in it to lose).</summary>
    internal static JsonObject Read(string path)
    {
        for (int attempt = 1; ; attempt++)
        {
            try
            {
                return File.Exists(path) && JsonNode.Parse(File.ReadAllText(path)) is JsonObject kept ? kept : new JsonObject();
            }
            catch (JsonException)
            {
                return new JsonObject();
            }
            catch (IOException) when (attempt < Attempts)
            {
                Thread.Sleep(BetweenAttempts);
            }
        }
    }

    /// <summary>Written beside and moved over, so a power loss leaves the old file or the new one.</summary>
    internal static void Change(string path, Action<JsonObject> change)
    {
        JsonObject document = Read(path);
        change(document);
        string next = path + ".new";
        File.WriteAllText(next, document.ToJsonString());
        File.Move(next, path, overwrite: true);
    }
}
