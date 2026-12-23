using Omni.Windows.App.Core;
using Omni.Windows.App.Features.Calls;
using Xunit;

namespace Omni.Windows.App.Tests;

/// The shared clipboard of a session (docs/decisions/remote-control-v2.md §3): which presses are a
/// paste that must wait for the clipboard to reach the peer.
public sealed class SessionClipboardTests
{
    [Theory]
    [InlineData((ushort)0x56, new ushort[] { 0x11 })] // V with Ctrl
    [InlineData((ushort)0x56, new ushort[] { 0xA3 })] // V with right Ctrl
    [InlineData((ushort)0x2D, new ushort[] { 0x10 })] // Insert with Shift
    [InlineData((ushort)0x2D, new ushort[] { 0xA0 })] // Insert with left Shift
    public void A_paste_is_recognised(ushort vk, ushort[] held)
        => Assert.True(SessionClipboard.IsPaste(vk, held));

    [Theory]
    [InlineData((ushort)0x56, new ushort[] { })] // V alone is typing
    [InlineData((ushort)0x56, new ushort[] { 0x10 })] // Shift+V too
    [InlineData((ushort)0x43, new ushort[] { 0x11 })] // Ctrl+C is a copy, not a paste
    [InlineData((ushort)0x2D, new ushort[] { 0x11 })] // Ctrl+Insert copies
    public void Anything_else_is_not_held(ushort vk, ushort[] held)
        => Assert.False(SessionClipboard.IsPaste(vk, held));

    /// Explorer reads the listing as FILEGROUPDESCRIPTORW: a count, then 592-byte descriptors in the
    /// listing's order (it asks for each file's bytes by that index), folders marked as folders, sizes
    /// past 4 GiB split high/low, names `\`-separated.
    [Fact]
    public void The_peers_files_are_described_to_explorer_in_listing_order()
    {
        CallClipboardFile[] files =
        [
            new("Project", 0, true),
            new("Project/big.bin", (5UL << 32) + 7, false),
        ];
        byte[] descriptor = VirtualFileDataObject.Descriptor(files);
        Assert.Equal(4 + 2 * 592, descriptor.Length);
        Assert.Equal(2u, BitConverter.ToUInt32(descriptor, 0));
        Span<byte> folder = descriptor.AsSpan(4, 592);
        Span<byte> file = descriptor.AsSpan(4 + 592, 592);
        Assert.Equal(0x10u, BitConverter.ToUInt32(folder[36..40]));
        Assert.Equal("Project", NameOf(folder));
        Assert.Equal(0x80u, BitConverter.ToUInt32(file[36..40]));
        Assert.Equal(5u, BitConverter.ToUInt32(file[64..68]));
        Assert.Equal(7u, BitConverter.ToUInt32(file[68..72]));
        Assert.Equal("Project\\big.bin", NameOf(file));
    }

    [Fact]
    public void A_path_longer_than_explorer_takes_is_noticed()
    {
        Assert.True(VirtualFileDataObject.Fits([new(new string('a', 259), 1, false)]));
        Assert.False(VirtualFileDataObject.Fits([new(new string('a', 260), 1, false)]));
    }

    [Theory]
    [InlineData(0.0, 0)]
    [InlineData(1.0, 65535)]
    [InlineData(-0.2, 0)]
    [InlineData(1.3, 65535)]
    [InlineData(0.5, 32768)]
    public void A_drop_point_maps_to_the_shared_screen(double at, ushort expected)
        => Assert.Equal(expected, MainWindow.ToUnit(at));

    private static string NameOf(Span<byte> descriptor)
        => System.Text.Encoding.Unicode.GetString(descriptor[72..(72 + 520)]).TrimEnd('\0');
}
