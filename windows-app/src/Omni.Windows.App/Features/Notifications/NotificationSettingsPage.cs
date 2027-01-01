using System;
using System.Collections.Generic;
using System.Linq;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Omni.Windows.App.Core;
using Omni.Windows.App.Features.Shared;

namespace Omni.Windows.App.Features.Notifications;

/// <summary>
/// Settings → «Уведомления» (docs/decisions/notifications.md): what notifies, how it shows, which sound.
/// Every change is saved at once; the page is rebuilt from the core on each opening.
/// </summary>
internal static class NotificationSettingsPage
{
    /// <summary>Fill <paramref name="page"/> (its title stays) from the core's settings; <paramref name="refused"/>:
    /// why the last change was not taken.</summary>
    internal static void Fill(PageColumns page, RustBridge bridge, Action<NotificationSettingsRecord> saved, string? refused = null)
    {
        while (page.Children.Count > 1)
        {
            page.Children.RemoveAt(page.Children.Count - 1);
        }

        NotificationSettingsRecord settings;
        try
        {
            settings = bridge.GetNotificationSettings();
        }
        catch (Exception ex)
        {
            page.Children.Add(new TextBlock { Text = Loc.F("Не удалось прочитать настройки: {0}", ex.Message), TextWrapping = TextWrapping.Wrap });
            return;
        }

        void Save(Func<NotificationSettingsRecord, NotificationSettingsRecord> change)
        {
            try
            {
                settings = bridge.SetNotificationSettings(change(settings));
                saved(settings);
            }
            catch (Exception ex)
            {
                // The switch shows what was not taken: the page is drawn again from what is in force, once the
                // control that called this is done.
                AppTrace.Write("notify/settings", ex.Message);
                _ = page.DispatcherQueue.TryEnqueue(() => Fill(page, bridge, saved, ex.Message));
            }
        }

        if (refused is not null)
        {
            page.Children.Add(new InfoBar
            {
                IsOpen = true,
                Severity = InfoBarSeverity.Error,
                Message = Loc.F("Не удалось сохранить настройку: {0}", refused),
            });
        }

        Group(page, Loc.T("Что приходит"));
        Toggle(page, Loc.T("Личные чаты"), Loc.T("Сообщения от контактов."), settings.PrivateChats, on => Save(s => s with { PrivateChats = on }));
        Toggle(page, Loc.T("Группы"), Loc.T("Строка, где вас упомянули, приходит всегда."), settings.Groups, on => Save(s => s with { Groups = on }));
        Toggle(page, Loc.T("Окно звонка поверх других"), Loc.T("Когда Omni свёрнут или за другими окнами, входящий звонок показывает небольшое окно в углу экрана."), settings.Calls, on => Save(s => s with { Calls = on }));

        Group(page, Loc.T("Как показывать"));
        Toggle(page, Loc.T("Всплывающие уведомления"), Loc.T("Сообщения в углу экрана, когда окно Omni не впереди. Не больше трёх чатов сразу."), settings.Popups, on => Save(s => s with { Popups = on }));
        ComboBox preview = new() { MinWidth = 220 };
        foreach ((string tag, string text) in new[] { ("full", Loc.T("Имя и текст")), ("name", Loc.T("Только имя")), ("nothing", Loc.T("Ничего — «Omni»")) })
        {
            preview.Items.Add(new ComboBoxItem { Content = text, Tag = tag });
        }
        preview.SelectedItem = preview.Items.OfType<ComboBoxItem>().FirstOrDefault(item => (string)item.Tag == settings.Preview);
        preview.SelectionChanged += (_, _) =>
        {
            if (preview.SelectedItem is ComboBoxItem { Tag: string tag } && tag != settings.Preview)
            {
                Save(s => s with { Preview = tag });
            }
        };
        page.Children.Add(new SettingRow { Header = Loc.T("Что видно в уведомлении"), Description = Loc.T("Для тех, кто может увидеть ваш экран."), Control = preview });

        Group(page, Loc.T("Звук"));
        Toggle(page, Loc.T("Звуки"), Loc.T("Сообщения, мелодия звонка, гудки."), settings.Sounds, on => Save(s => s with { Sounds = on }));
        Toggle(page, Loc.T("Звук, когда окно открыто"), Loc.T("Для чатов, кроме открытого."), settings.SoundWhenOpen, on => Save(s => s with { SoundWhenOpen = on }));

        Group(page, Loc.T("Звуки личных чатов"));
        Picker(page, Loc.T("Сообщение"), NotificationSounds.SoundKind.Message, settings.MessageSound, id => Save(s => s with { MessageSound = id }));
        Picker(page, Loc.T("Входящий звонок"), NotificationSounds.SoundKind.Incoming, settings.IncomingCallSound, id => Save(s => s with { IncomingCallSound = id }));
        Picker(page, Loc.T("Исходящий звонок"), NotificationSounds.SoundKind.Outgoing, settings.OutgoingCallSound, id => Save(s => s with { OutgoingCallSound = id }));

        Group(page, Loc.T("Звуки групп"));
        Picker(page, Loc.T("Сообщение"), NotificationSounds.SoundKind.Message, settings.GroupMessageSound, id => Save(s => s with { GroupMessageSound = id }));
        Picker(page, Loc.T("Звонок в группе"), NotificationSounds.SoundKind.Incoming, settings.GroupIncomingCallSound, id => Save(s => s with { GroupIncomingCallSound = id }));
        Picker(page, Loc.T("Ожидание в своём звонке"), NotificationSounds.SoundKind.Outgoing, settings.GroupOutgoingCallSound, id => Save(s => s with { GroupOutgoingCallSound = id }));
        page.Children.Add(new TextBlock
        {
            Text = Loc.T("Свой звук и выключение уведомлений для одного чата — правой кнопкой по чату в списке."),
            TextWrapping = TextWrapping.Wrap,
            Opacity = 0.7,
            Margin = new Thickness(0, 8, 0, 0),
        });
    }

    private static void Group(PageColumns page, string title)
        => page.Children.Add(new TextBlock { Text = title, Style = (Style)Application.Current.Resources["SettingGroupTitleTextStyle"] });

    private static void Toggle(PageColumns page, string header, string description, bool on, Action<bool> changed)
    {
        ToggleSwitch toggle = new() { IsOn = on, MinWidth = 0, OnContent = Loc.T("Вкл"), OffContent = Loc.T("Выкл") };
        toggle.Toggled += (_, _) => changed(toggle.IsOn);
        page.Children.Add(new SettingRow { Header = header, Description = description, Control = toggle });
    }

    /// <summary>A sound list (its own kind first, then any other) and «Прослушать».</summary>
    private static void Picker(PageColumns page, string header, NotificationSounds.SoundKind kind, string current, Action<string> changed)
    {
        ComboBox box = new() { MinWidth = 220, MaxDropDownHeight = 480 };
        box.Items.Add(Loc.Item("Без звука", NotificationSounds.None));
        foreach (NotificationSounds.Sound sound in NotificationSounds.For(kind))
        {
            var item = new ComboBoxItem { Tag = sound.Id };
            Loc.Put(item, "Content", () => NotificationSounds.Label(sound, kind));
            box.Items.Add(item);
        }
        box.SelectedItem = box.Items.OfType<ComboBoxItem>().FirstOrDefault(item => (string)item.Tag == current);
        box.SelectionChanged += (_, _) =>
        {
            if (box.SelectedItem is ComboBoxItem { Tag: string id })
            {
                NotificationSounds.Play(id);
                changed(id);
            }
        };
        Button listen = new()
        {
            Content = new FontIcon { Glyph = "\uE768", FontSize = 14 },
            Padding = new Thickness(10, 7, 10, 7),
        };
        ToolTipService.SetToolTip(listen, Loc.T("Прослушать"));
        Microsoft.UI.Xaml.Automation.AutomationProperties.SetName(listen, Loc.F("Прослушать: {0}", header));
        listen.Click += (_, _) =>
        {
            if (box.SelectedItem is ComboBoxItem { Tag: string id })
            {
                NotificationSounds.Play(id);
            }
        };
        StackPanel control = new() { Orientation = Orientation.Horizontal, Spacing = 8 };
        control.Children.Add(box);
        control.Children.Add(listen);
        page.Children.Add(new SettingRow { Header = header, Control = control });
    }
}
