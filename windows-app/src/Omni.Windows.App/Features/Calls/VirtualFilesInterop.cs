using System.Runtime.InteropServices;
using System.Runtime.InteropServices.Marshalling;

namespace Omni.Windows.App.Features.Calls;

// The OLE contracts for "virtual files" on the clipboard (docs/decisions/session-files.md): Explorer
// reads CFSTR_FILEDESCRIPTORW for the names and sizes and CFSTR_FILECONTENTS for each file as an
// IStream, so the bytes are pulled only when pasted. Source-generated COM: survives trimming.

[StructLayout(LayoutKind.Sequential)]
internal struct FormatEtc
{
    public ushort Format;
    public IntPtr TargetDevice;
    public uint Aspect;
    public int Index;
    public uint Tymed;
}

[StructLayout(LayoutKind.Sequential)]
internal struct StgMedium
{
    public uint Tymed;
    public IntPtr Handle;
    public IntPtr ReleaseOwner;
}

[StructLayout(LayoutKind.Sequential)]
internal struct StatStg
{
    public IntPtr Name;
    public uint Type;
    public ulong Size;
    public long Modified;
    public long Created;
    public long Accessed;
    public uint Mode;
    public uint LocksSupported;
    public Guid Clsid;
    public uint StateBits;
    public uint Reserved;
}

[GeneratedComInterface]
[Guid("0000010e-0000-0000-C000-000000000046")]
internal partial interface IDataObjectNative
{
    [PreserveSig] int GetData(in FormatEtc format, out StgMedium medium);
    [PreserveSig] int GetDataHere(in FormatEtc format, ref StgMedium medium);
    [PreserveSig] int QueryGetData(in FormatEtc format);
    [PreserveSig] int GetCanonicalFormatEtc(in FormatEtc formatIn, out FormatEtc formatOut);
    [PreserveSig] int SetData(in FormatEtc format, in StgMedium medium, int release);
    [PreserveSig] int EnumFormatEtc(uint direction, out IntPtr enumerator);
    [PreserveSig] int DAdvise(in FormatEtc format, uint flags, IntPtr sink, out uint connection);
    [PreserveSig] int DUnadvise(uint connection);
    [PreserveSig] int EnumDAdvise(out IntPtr enumerator);
}

/// Lets Explorer copy in its own background thread instead of the one that pasted.
[GeneratedComInterface]
[Guid("3D8B0590-F691-11d2-8EA9-006097DF5BD4")]
internal partial interface IDataObjectAsyncCapability
{
    [PreserveSig] int SetAsyncMode(int doOpAsync);
    [PreserveSig] int GetAsyncMode(out int isOpAsync);
    [PreserveSig] int StartOperation(IntPtr bindContext);
    [PreserveSig] int InOperation(out int inAsyncOp);
    [PreserveSig] int EndOperation(int result, IntPtr bindContext, uint effects);
}

[GeneratedComInterface]
[Guid("0000000c-0000-0000-C000-000000000046")]
internal unsafe partial interface IStreamNative
{
    [PreserveSig] int Read(byte* buffer, uint count, uint* read);
    [PreserveSig] int Write(byte* buffer, uint count, uint* written);
    [PreserveSig] int Seek(long move, uint origin, ulong* position);
    [PreserveSig] int SetSize(ulong size);
    [PreserveSig] int CopyTo(IntPtr stream, ulong count, ulong* read, ulong* written);
    [PreserveSig] int Commit(uint flags);
    [PreserveSig] int Revert();
    [PreserveSig] int LockRegion(ulong offset, ulong count, uint type);
    [PreserveSig] int UnlockRegion(ulong offset, ulong count, uint type);
    [PreserveSig] int Stat(StatStg* stat, uint flags);
    [PreserveSig] int Clone(out IntPtr stream);
}

internal static partial class Ole
{
    internal const int S_OK = 0;
    internal const int S_FALSE = 1;
    internal const int E_NOTIMPL = unchecked((int)0x80004001);
    internal const int E_FAIL = unchecked((int)0x80004005);
    internal const int E_INVALIDARG = unchecked((int)0x80070057);
    internal const int STG_E_INVALIDFUNCTION = unchecked((int)0x80030001);
    internal const int STG_E_READFAULT = unchecked((int)0x8003001E);
    internal const int DV_E_FORMATETC = unchecked((int)0x80040064);
    internal const int DV_E_TYMED = unchecked((int)0x80040069);
    internal const int OLE_E_ADVISENOTSUPPORTED = unchecked((int)0x80040003);

    internal const uint TymedHGlobal = 1;
    internal const uint TymedIStream = 4;
    internal const uint AspectContent = 1;

    [LibraryImport("ole32.dll")]
    internal static partial int OleInitialize(IntPtr reserved);

    [LibraryImport("ole32.dll")]
    internal static partial int OleSetClipboard(IntPtr dataObject);

    [LibraryImport("ole32.dll")]
    internal static partial int OleIsCurrentClipboard(IntPtr dataObject);

    [LibraryImport("ole32.dll")]
    internal static partial int OleGetClipboard(out IntPtr dataObject);

    [LibraryImport("ole32.dll")]
    internal static partial void ReleaseStgMedium(ref StgMedium medium);

    [LibraryImport("user32.dll", EntryPoint = "RegisterClipboardFormatW", StringMarshalling = StringMarshalling.Utf16)]
    internal static partial uint RegisterClipboardFormat(string name);

    [LibraryImport("shell32.dll")]
    internal static partial int SHCreateStdEnumFmtEtc(uint count, [In] FormatEtc[] formats, out IntPtr enumerator);

    [LibraryImport("kernel32.dll")]
    internal static partial IntPtr GlobalAlloc(uint flags, nuint bytes);

    [LibraryImport("kernel32.dll")]
    internal static partial IntPtr GlobalLock(IntPtr memory);

    [LibraryImport("kernel32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    internal static partial bool GlobalUnlock(IntPtr memory);

    [LibraryImport("kernel32.dll")]
    internal static partial nuint GlobalSize(IntPtr memory);

    internal static readonly ushort FileDescriptorFormat = (ushort)RegisterClipboardFormat("FileGroupDescriptorW");
    internal static readonly ushort FileContentsFormat = (ushort)RegisterClipboardFormat("FileContents");
    internal static readonly ushort PreferredDropEffectFormat = (ushort)RegisterClipboardFormat("Preferred DropEffect");

    /// A movable HGLOBAL holding `bytes`.
    internal static unsafe IntPtr GlobalOf(ReadOnlySpan<byte> bytes)
    {
        IntPtr memory = GlobalAlloc(0x0042 /* GMEM_MOVEABLE | GMEM_ZEROINIT */, (nuint)Math.Max(1, bytes.Length));
        if (memory == IntPtr.Zero)
        {
            return IntPtr.Zero;
        }

        byte* target = (byte*)GlobalLock(memory);
        bytes.CopyTo(new Span<byte>(target, bytes.Length));
        GlobalUnlock(memory);
        return memory;
    }
}
