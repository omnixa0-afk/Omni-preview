using System.Runtime.InteropServices;
using System.Runtime.InteropServices.Marshalling;
using Omni.Windows.App.Core;

namespace Omni.Windows.App.Features.Calls;

/// <summary>
/// The peer's copied files on our clipboard as "virtual files" (docs/decisions/session-files.md): the
/// listing goes out as FileGroupDescriptorW, and each file as an IStream that reads it over the
/// session-file stream only when Explorer (or any program) pastes it — nothing is fetched ahead, and a
/// 50 GB copy costs nothing until it is pasted. Lives on <see cref="ClipboardOwnerThread"/>, which
/// serves every call to it, so a slow read never stalls the window.
/// </summary>
[GeneratedComClass]
internal sealed partial class VirtualFileDataObject : IDataObjectNative, IDataObjectAsyncCapability
{
    private const uint FdAttributes = 0x4;
    private const uint FdFileSize = 0x40;
    private const uint FdProgressUi = 0x4000;
    private const uint FdUnicode = 0x80000000;
    private const uint FileAttributeDirectory = 0x10;
    private const uint FileAttributeNormal = 0x80;
    private const int DescriptorBytes = 592; // FILEDESCRIPTORW
    private const int NameChars = 260;
    private const uint DropEffectCopy = 1;

    private readonly RustBridge bridge;
    private readonly string offerId;
    private readonly IReadOnlyList<CallClipboardFile> files;
    private readonly Action<ulong> opened;
    private readonly Action<ulong> closed;
    private bool asyncMode = true;
    private bool inOperation;

    internal VirtualFileDataObject(RustBridge bridge, string offerId, IReadOnlyList<CallClipboardFile> files, Action<ulong> opened, Action<ulong> closed)
    {
        this.bridge = bridge;
        this.offerId = offerId;
        this.files = files;
        this.opened = opened;
        this.closed = closed;
    }

    /// Every listed path fits a descriptor's name (MAX_PATH, the terminator included).
    internal static bool Fits(IReadOnlyList<CallClipboardFile> files) => files.All(file => file.Path.Length < NameChars);

    /// FILEGROUPDESCRIPTORW for the listing: the count, then one descriptor per entry, in the
    /// listing's order — Explorer asks for FileContents by that same index.
    internal static byte[] Descriptor(IReadOnlyList<CallClipboardFile> files)
    {
        byte[] buffer = new byte[4 + files.Count * DescriptorBytes];
        BitConverter.TryWriteBytes(buffer.AsSpan(0, 4), (uint)files.Count);
        for (int i = 0; i < files.Count; i++)
        {
            CallClipboardFile file = files[i];
            Span<byte> d = buffer.AsSpan(4 + i * DescriptorBytes, DescriptorBytes);
            BitConverter.TryWriteBytes(d[0..4], FdAttributes | FdFileSize | FdProgressUi | FdUnicode);
            BitConverter.TryWriteBytes(d[36..40], file.IsDir ? FileAttributeDirectory : FileAttributeNormal);
            BitConverter.TryWriteBytes(d[64..68], (uint)(file.Size >> 32));
            BitConverter.TryWriteBytes(d[68..72], (uint)(file.Size & 0xFFFF_FFFF));
            string name = file.Path.Replace('/', '\\');
            System.Text.Encoding.Unicode.GetBytes(name, d[72..(72 + NameChars * 2)]);
        }

        return buffer;
    }

    public int GetData(in FormatEtc format, out StgMedium medium)
    {
        medium = default;
        if (format.Format == Ole.FileDescriptorFormat && (format.Tymed & Ole.TymedHGlobal) != 0)
        {
            return Global(Descriptor(files), out medium);
        }

        if (format.Format == Ole.PreferredDropEffectFormat && (format.Tymed & Ole.TymedHGlobal) != 0)
        {
            return Global(BitConverter.GetBytes(DropEffectCopy), out medium);
        }

        if (format.Format == Ole.FileContentsFormat && (format.Tymed & Ole.TymedIStream) != 0)
        {
            if (format.Index < 0 || format.Index >= files.Count || files[format.Index].IsDir)
            {
                return Ole.DV_E_FORMATETC;
            }

            VirtualFileStream stream = new(bridge, offerId, (uint)format.Index, files[format.Index], opened, closed);
            IntPtr pointer = ComInterop.InterfaceOf(stream, typeof(IStreamNative).GUID);
            if (pointer == IntPtr.Zero)
            {
                return Ole.E_FAIL;
            }

            medium = new StgMedium { Tymed = Ole.TymedIStream, Handle = pointer };
            return Ole.S_OK;
        }

        return Ole.DV_E_FORMATETC;
    }

    private static int Global(byte[] bytes, out StgMedium medium)
    {
        IntPtr memory = Ole.GlobalOf(bytes);
        medium = new StgMedium { Tymed = Ole.TymedHGlobal, Handle = memory };
        return memory == IntPtr.Zero ? Ole.E_FAIL : Ole.S_OK;
    }

    public int GetDataHere(in FormatEtc format, ref StgMedium medium) => Ole.E_NOTIMPL;

    public int QueryGetData(in FormatEtc format)
    {
        bool known = (format.Format == Ole.FileDescriptorFormat && (format.Tymed & Ole.TymedHGlobal) != 0)
            || (format.Format == Ole.PreferredDropEffectFormat && (format.Tymed & Ole.TymedHGlobal) != 0)
            || (format.Format == Ole.FileContentsFormat && (format.Tymed & Ole.TymedIStream) != 0);
        return known ? Ole.S_OK : Ole.DV_E_FORMATETC;
    }

    public int GetCanonicalFormatEtc(in FormatEtc formatIn, out FormatEtc formatOut)
    {
        formatOut = formatIn;
        formatOut.TargetDevice = IntPtr.Zero;
        return 0x00040130; // DATA_S_SAMEFORMATETC
    }

    /// Explorer tells us how a paste went ("Performed DropEffect", "Paste Succeeded"): taken and let go.
    public int SetData(in FormatEtc format, in StgMedium medium, int release)
    {
        if (release != 0)
        {
            StgMedium owned = medium;
            Ole.ReleaseStgMedium(ref owned);
        }

        return Ole.S_OK;
    }

    public int EnumFormatEtc(uint direction, out IntPtr enumerator)
    {
        enumerator = IntPtr.Zero;
        if (direction != 1 /* DATADIR_GET */)
        {
            return Ole.E_NOTIMPL;
        }

        FormatEtc[] formats =
        [
            new() { Format = Ole.FileDescriptorFormat, Aspect = Ole.AspectContent, Index = -1, Tymed = Ole.TymedHGlobal },
            new() { Format = Ole.FileContentsFormat, Aspect = Ole.AspectContent, Index = -1, Tymed = Ole.TymedIStream },
            new() { Format = Ole.PreferredDropEffectFormat, Aspect = Ole.AspectContent, Index = -1, Tymed = Ole.TymedHGlobal },
        ];
        return Ole.SHCreateStdEnumFmtEtc((uint)formats.Length, formats, out enumerator);
    }

    public int DAdvise(in FormatEtc format, uint flags, IntPtr sink, out uint connection)
    {
        connection = 0;
        return Ole.OLE_E_ADVISENOTSUPPORTED;
    }

    public int DUnadvise(uint connection) => Ole.OLE_E_ADVISENOTSUPPORTED;

    public int EnumDAdvise(out IntPtr enumerator)
    {
        enumerator = IntPtr.Zero;
        return Ole.OLE_E_ADVISENOTSUPPORTED;
    }

    public int SetAsyncMode(int doOpAsync)
    {
        asyncMode = doOpAsync != 0;
        return Ole.S_OK;
    }

    public int GetAsyncMode(out int isOpAsync)
    {
        isOpAsync = asyncMode ? 1 : 0;
        return Ole.S_OK;
    }

    public int StartOperation(IntPtr bindContext)
    {
        inOperation = true;
        return Ole.S_OK;
    }

    public int InOperation(out int inAsyncOp)
    {
        inAsyncOp = inOperation ? 1 : 0;
        return Ole.S_OK;
    }

    public int EndOperation(int result, IntPtr bindContext, uint effects)
    {
        inOperation = false;
        return Ole.S_OK;
    }
}

/// <summary>
/// One of the peer's files as an IStream: opened on the first read, read ahead by the core, reopened
/// at the new offset if a reader seeks. Closed at its end, or when COM lets it go.
/// </summary>
[GeneratedComClass]
internal sealed unsafe partial class VirtualFileStream : IStreamNative
{
    private readonly RustBridge bridge;
    private readonly string offerId;
    private readonly uint index;
    private readonly CallClipboardFile file;
    private readonly Action<ulong> opened;
    private readonly Action<ulong> closed;
    private ulong? reader;
    private ulong position;

    internal VirtualFileStream(RustBridge bridge, string offerId, uint index, CallClipboardFile file, Action<ulong> opened, Action<ulong> closed)
    {
        this.bridge = bridge;
        this.offerId = offerId;
        this.index = index;
        this.file = file;
        this.opened = opened;
        this.closed = closed;
    }

    ~VirtualFileStream() => Close();

    private void Close()
    {
        if (reader is { } open)
        {
            reader = null;
            bridge.CloseCallClipboardItem(open);
            closed(open);
        }
    }

    public int Read(byte* buffer, uint count, uint* read)
    {
        uint done = 0;
        try
        {
            if (position < file.Size && reader is null)
            {
                ulong open = bridge.OpenCallClipboardItem(offerId, index, position).Reader;
                reader = open;
                opened(open);
            }

            while (done < count && reader is { } open)
            {
                long n = bridge.ReadCallClipboardItem(open, new Span<byte>(buffer + done, (int)Math.Min(count - done, 1u << 20)));
                if (n < 0)
                {
                    Close();
                    return Ole.STG_E_READFAULT; // the stream broke or the session ended
                }

                if (n == 0)
                {
                    Close();
                    if (position < file.Size)
                    {
                        return Ole.STG_E_READFAULT; // short of the file: never a cut file taken as whole
                    }

                    break;
                }

                done += (uint)n;
                position += (ulong)n;
            }
        }
        catch (Exception ex)
        {
            AppTrace.WriteFailure("session-clipboard", "read a session file", ex);
            Close();
            return Ole.STG_E_READFAULT;
        }

        if (read != null)
        {
            *read = done;
        }

        return Ole.S_OK; // fewer bytes than asked: the end
    }

    public int Write(byte* buffer, uint count, uint* written) => Ole.STG_E_INVALIDFUNCTION;

    public int Seek(long move, uint origin, ulong* newPosition)
    {
        long target = origin switch
        {
            0 => move,
            1 => (long)position + move,
            2 => (long)file.Size + move,
            _ => -1,
        };
        if (target < 0)
        {
            return Ole.STG_E_INVALIDFUNCTION;
        }

        if ((ulong)target != position)
        {
            Close(); // the core reads from an offset: the next read opens there
            position = (ulong)target;
        }

        if (newPosition != null)
        {
            *newPosition = position;
        }

        return Ole.S_OK;
    }

    public int SetSize(ulong size) => Ole.STG_E_INVALIDFUNCTION;

    /// Some programs copy a stream out with CopyTo rather than Read: the same reads, written on.
    public int CopyTo(IntPtr stream, ulong count, ulong* read, ulong* written)
    {
        if (stream == IntPtr.Zero)
        {
            return Ole.E_INVALIDARG;
        }

        var write = (delegate* unmanaged[Stdcall]<IntPtr, byte*, uint, uint*, int>)(*(void***)stream)[4]; // ISequentialStream::Write
        byte[] chunk = new byte[1 << 20];
        ulong totalRead = 0, totalWritten = 0;
        int result = Ole.S_OK;
        fixed (byte* bytes = chunk)
        {
            while (totalRead < count)
            {
                uint got = 0;
                result = Read(bytes, (uint)Math.Min((ulong)chunk.Length, count - totalRead), &got);
                if (result < 0 || got == 0)
                {
                    break;
                }

                totalRead += got;
                uint put = 0;
                result = write(stream, bytes, got, &put);
                totalWritten += put;
                if (result < 0 || put != got)
                {
                    result = result < 0 ? result : Ole.STG_E_READFAULT;
                    break;
                }
            }
        }

        if (read != null)
        {
            *read = totalRead;
        }

        if (written != null)
        {
            *written = totalWritten;
        }

        return result < 0 ? result : Ole.S_OK;
    }

    public int Commit(uint flags) => Ole.S_OK;

    public int Revert() => Ole.S_OK;

    public int LockRegion(ulong offset, ulong count, uint type) => Ole.STG_E_INVALIDFUNCTION;

    public int UnlockRegion(ulong offset, ulong count, uint type) => Ole.STG_E_INVALIDFUNCTION;

    public int Stat(StatStg* stat, uint flags)
    {
        if (stat == null)
        {
            return Ole.E_INVALIDARG;
        }

        *stat = default;
        stat->Type = 2; // STGTY_STREAM
        stat->Size = file.Size;
        if ((flags & 1 /* STATFLAG_NONAME */) == 0)
        {
            string name = file.Path[(file.Path.LastIndexOf('/') + 1)..];
            stat->Name = Marshal.StringToCoTaskMemUni(name);
        }

        return Ole.S_OK;
    }

    public int Clone(out IntPtr stream)
    {
        stream = IntPtr.Zero;
        return Ole.E_NOTIMPL;
    }
}

internal static class ComInterop
{
    private static readonly StrategyBasedComWrappers Wrappers = new();

    /// A COM pointer to `instance` as interface `iid` (one reference, the caller's), or zero.
    internal static IntPtr InterfaceOf(object instance, Guid iid)
    {
        IntPtr unknown = Wrappers.GetOrCreateComInterfaceForObject(instance, CreateComInterfaceFlags.None);
        try
        {
            return Marshal.QueryInterface(unknown, in iid, out IntPtr pointer) == 0 ? pointer : IntPtr.Zero;
        }
        finally
        {
            Marshal.Release(unknown);
        }
    }
}
