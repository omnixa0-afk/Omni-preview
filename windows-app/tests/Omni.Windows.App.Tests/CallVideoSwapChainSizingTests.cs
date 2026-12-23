using Omni.Windows.App.Features.Calls;
using Xunit;

namespace Omni.Windows.App.Tests;

/// The remote-video SwapChainPanel is sized in physical pixels, but the panel lays its content out
/// in DIPs and applies its composition scale (the DPI scale). The swapchain matrix must be the inverse of
/// that scale, or a 125% window shows the picture 1.25x too large (clipped, with remote-control
/// clicks off target) while 100% happens to look right. This pins backbuffer x matrix == DIPs.
public sealed class CallVideoSwapChainSizingTests
{
    [Fact]
    public void A_100_percent_panel_needs_no_scale_and_no_matrix_change()
    {
        (int width, int height, float matrixX, float matrixY) =
            CallVideoService.ResolveRemoteSwapChainSizing(1536, 864, 1f, 1f);

        Assert.Equal(1536, width);
        Assert.Equal(864, height);
        Assert.Equal(1f, matrixX);
        Assert.Equal(1f, matrixY);
    }

    [Fact]
    public void A_125_percent_panel_gets_a_125_percent_backbuffer_and_an_inverse_matrix()
    {
        // The reported FHD case: an app surface of 1536x864 DIP at 125% Windows scaling paints on a
        // 1920x1080 physical panel. The backbuffer is pixel-sized, so the matrix has to bring it
        // back to 1536x864 DIP — otherwise it is drawn at 1920x1080 DIP and the right/bottom clip.
        (int width, int height, float matrixX, float matrixY) =
            CallVideoService.ResolveRemoteSwapChainSizing(1536, 864, 1.25f, 1.25f);

        Assert.Equal(1920, width);
        Assert.Equal(1080, height);
        Assert.Equal(0.8f, matrixX, 3);
        Assert.Equal(0.8f, matrixY, 3);
        Assert.Equal(1536d, width * matrixX, 3);
        Assert.Equal(864d, height * matrixY, 3);
    }

    [Theory]
    [InlineData(1.0f)]
    [InlineData(1.25f)]
    [InlineData(1.5f)]
    [InlineData(1.75f)]
    [InlineData(2.0f)]
    public void The_backbuffer_times_the_matrix_is_always_the_panels_DIP_size(float scale)
    {
        const double dockWidth = 1280;
        const double dockHeight = 720;
        (int width, int height, float matrixX, float matrixY) =
            CallVideoService.ResolveRemoteSwapChainSizing(dockWidth, dockHeight, scale, scale);

        Assert.Equal(dockWidth, width * matrixX, 3);
        Assert.Equal(dockHeight, height * matrixY, 3);
    }

    [Fact]
    public void A_panel_before_layout_falls_back_but_keeps_the_inverse_scale()
    {
        // ActualWidth is 0 until layout; the placeholder size is corrected on the first SizeChanged.
        (int width, int height, float matrixX, float matrixY) =
            CallVideoService.ResolveRemoteSwapChainSizing(0, 0, 1.25f, 1.25f);

        Assert.Equal(1280, width);
        Assert.Equal(720, height);
        Assert.Equal(0.8f, matrixX, 3);
        Assert.Equal(0.8f, matrixY, 3);

        // Negative half: a compositor that reports no scale yet must not divide by zero.
        (_, _, float one, _) = CallVideoService.ResolveRemoteSwapChainSizing(0, 0, 0f, -1f);
        Assert.Equal(1f, one);
    }
}
