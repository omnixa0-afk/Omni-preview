using System.Numerics;
using Microsoft.UI.Composition;
using Microsoft.UI.Xaml;
using Windows.UI.ViewManagement;

namespace Omni.Windows.App.Features.Shared;

/// The short movements of the recording controls. With animations off in Windows, things are simply there.
internal static class RecordingMotion
{
    private static readonly UISettings settings = new();

    private static readonly TimeSpan Quick = TimeSpan.FromMilliseconds(220);

    /// Into its place from a smaller (or larger) size, a little past it and back.
    internal static void Pop(UIElement element, float from)
    {
        if (!settings.AnimationsEnabled)
        {
            return;
        }

        Compositor compositor = Microsoft.UI.Xaml.Media.CompositionTarget.GetCompositorForCurrentThread();
        if (element is FrameworkElement { Width: > 0 } sized)
        {
            element.CenterPoint = new Vector3((float)sized.Width / 2, (float)sized.Height / 2, 0);
        }

        Vector3KeyFrameAnimation scale = compositor.CreateVector3KeyFrameAnimation();
        scale.Target = "Scale";
        scale.InsertKeyFrame(0, new Vector3(from));
        scale.InsertKeyFrame(1, Vector3.One, compositor.CreateCubicBezierEasingFunction(new Vector2(0.2f, 1.4f), new Vector2(0.4f, 1)));
        scale.Duration = Quick;
        element.StartAnimation(scale);
    }

    internal static void SlideIn(UIElement element, float fromRight) => Move(element, new Vector3(fromRight, 0, 0));

    internal static void Rise(UIElement element, float fromBelow) => Move(element, new Vector3(0, fromBelow, 0));

    private static void Move(UIElement element, Vector3 from)
    {
        if (!settings.AnimationsEnabled)
        {
            return;
        }

        Compositor compositor = Microsoft.UI.Xaml.Media.CompositionTarget.GetCompositorForCurrentThread();
        Vector3KeyFrameAnimation move = compositor.CreateVector3KeyFrameAnimation();
        move.Target = "Translation";
        move.InsertKeyFrame(0, from);
        move.InsertKeyFrame(1, Vector3.Zero, compositor.CreateCubicBezierEasingFunction(new Vector2(0.1f, 0.9f), new Vector2(0.2f, 1)));
        move.Duration = Quick;
        element.StartAnimation(move);

        ScalarKeyFrameAnimation fade = compositor.CreateScalarKeyFrameAnimation();
        fade.Target = "Opacity";
        fade.InsertKeyFrame(0, 0);
        fade.InsertKeyFrame(1, 1);
        fade.Duration = Quick;
        element.StartAnimation(fade);
    }
}
