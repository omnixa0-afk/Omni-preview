using System.Text.Json;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Omni.Windows.App.Core;
using Omni.Windows.App.Presentation;
using Omni.Windows.App.ViewModels;
using Windows.ApplicationModel.DataTransfer;

namespace Omni.Windows.App;

public sealed partial class MainWindow
{
    private void OnPingClicked(object sender, RoutedEventArgs e)
    {
        try
        {
            string response = rustBridge.Ping();
            DiagnosticsPingStatusTextBlock.Text = Loc.F("Ответ ядра: {0}", response);
        }
        catch (Exception ex)
        {
            DiagnosticsPingStatusTextBlock.Text = Loc.F("Ошибка вызова: {0}", ex.Message);
        }
    }

    private async void OnRetryBootClicked(object sender, RoutedEventArgs e)
        => await BootAsync();

    private async void OnDeleteLocalDataAndRetryBootClicked(object sender, RoutedEventArgs e)
    {
        if (isOnboardingBusy)
        {
            return;
        }

        ContentDialog dialog = new()
        {
            Title = Loc.T("Удалить локальные данные?"),
            Content = Loc.T("Это удалит текущую локальную базу этого окна и создаст новую пустую базу. Локальные чаты, контакты и ключи на этом устройстве будут потеряны."),
            PrimaryButtonText = Loc.T("Удалить и создать новую"),
            CloseButtonText = Loc.T("Отмена"),
            XamlRoot = Content.XamlRoot,
            RequestedTheme = Presentation.MainWindowPresentation.ActiveTheme,
        };

        if (await dialog.ShowAsync() != ContentDialogResult.Primary)
        {
            return;
        }

        try
        {
            isOnboardingBusy = true;
            UpdateControlStates();

            await Task.Run(() => rustBridge.ResetLocalData());
            await BootAsync();
        }
        catch (Exception ex)
        {
            ShowOnboardingStep(
                OnboardingStep.BootRecovery,
                Loc.F("Не удалось удалить локальные данные: {0}", NormalizeUserError(ex)));
        }
        finally
        {
            isOnboardingBusy = false;
            UpdateControlStates();
        }
    }
}
