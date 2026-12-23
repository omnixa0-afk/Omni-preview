using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Text;
using System.Text.Json;
using Microsoft.Win32.SafeHandles;
using Omni.Windows.App.Core;

namespace Omni.Windows.App.Features.Calls;

internal static class CallEndDiagnostics
{
    private const uint ThreadQueryInformation = 0x0040;
    private const int ThreadQuerySetWin32StartAddress = 9;
    private const uint GetModuleHandleExFromAddressUnchangedRefcount = 0x0006;

    internal static string TraceSessionId(string sessionId)
        => string.IsNullOrWhiteSpace(sessionId) ? "none" : sessionId;

    internal static string StopContext(string sessionId, string origin)
        => $"session={TraceSessionId(sessionId)} origin={origin}";

    internal static void WriteStop(string context, string stage)
        => AppTrace.Write("media/call-stop", $"{context} stage={stage}");

    internal static async Task WriteLateAsync(string stopContext, string nativeAtStart)
    {
        await Task.Delay(TimeSpan.FromSeconds(5)).ConfigureAwait(false);
        Write("media/call-end-objects-late", stopContext, nativeAtStart);
    }

    internal static string ReadNativeObjects(string context)
    {
        try
        {
            return NativeWebRtcMediaEngine.ReadProcessObjectsJson();
        }
        catch (Exception ex)
        {
            AppTrace.WriteFailure("media/call-end-sample-error", $"{context} sample=native", ex);
            return "null";
        }
    }

    internal static void Write(string category, string stopContext, string nativeAtStart)
    {
        if (!AppTrace.IsEnabled)
        {
            return;
        }

        string native = ReadNativeObjects(stopContext);
        int? threadCount = null;
        long? privateBytes = null;
        string threadModules = "null";
        try
        {
            using Process process = Process.GetCurrentProcess();
            privateBytes = process.PrivateMemorySize64;
            ProcessThreadCollection threads = process.Threads;
            threadCount = threads.Count;
            threadModules = ReadThreadModules(process.Handle, threads);
        }
        catch (Exception ex)
        {
            AppTrace.WriteFailure("media/call-end-sample-error", $"{stopContext} sample=process", ex);
        }

        AppTrace.Write(category, $"{stopContext} threads={threadCount?.ToString() ?? "unknown"} " +
            $"private_bytes={privateBytes?.ToString() ?? "unknown"} " +
            $"thread_start_modules={threadModules} native_at_start={nativeAtStart} native={native}");
    }

    private static string ReadThreadModules(IntPtr process, ProcessThreadCollection threads)
    {
        var modules = new Dictionary<IntPtr, string>();
        var counts = new SortedDictionary<string, int>(StringComparer.OrdinalIgnoreCase);
        var path = new StringBuilder(1024);
        foreach (ProcessThread thread in threads)
        {
            using (thread)
            {
                string name = "unknown";
                using SafeWaitHandle threadHandle = OpenThread(ThreadQueryInformation, false, (uint)thread.Id);
                if (!threadHandle.IsInvalid &&
                    NtQueryInformationThread(threadHandle, ThreadQuerySetWin32StartAddress,
                        out IntPtr startAddress, IntPtr.Size, IntPtr.Zero) == 0 &&
                    startAddress != IntPtr.Zero &&
                    GetModuleHandleExW(GetModuleHandleExFromAddressUnchangedRefcount, startAddress, out IntPtr module))
                {
                    if (!modules.TryGetValue(module, out string? moduleName))
                    {
                        path.Clear();
                        uint length = K32GetModuleFileNameExW(process, module, path, (uint)path.Capacity);
                        moduleName = length > 0 && length < path.Capacity
                            ? Path.GetFileName(path.ToString())
                            : "unknown";
                        modules.Add(module, moduleName);
                    }

                    name = moduleName;
                }

                counts[name] = counts.GetValueOrDefault(name) + 1;
            }
        }

        return "{" + string.Join(",", counts.Select(pair => $"\"{JsonEncodedText.Encode(pair.Key)}\":{pair.Value}")) + "}";
    }

    [DllImport("kernel32.dll", ExactSpelling = true)]
    private static extern SafeWaitHandle OpenThread(
        uint desiredAccess, [MarshalAs(UnmanagedType.Bool)] bool inheritHandle, uint threadId);

    [DllImport("ntdll.dll", ExactSpelling = true)]
    private static extern int NtQueryInformationThread(
        SafeWaitHandle thread, int informationClass, out IntPtr startAddress, int length, IntPtr returnLength);

    [DllImport("kernel32.dll", ExactSpelling = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool GetModuleHandleExW(uint flags, IntPtr address, out IntPtr module);

    [DllImport("kernel32.dll", ExactSpelling = true, CharSet = CharSet.Unicode)]
    private static extern uint K32GetModuleFileNameExW(IntPtr process, IntPtr module, StringBuilder path, uint size);
}
