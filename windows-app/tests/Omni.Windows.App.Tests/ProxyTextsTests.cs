using Omni.Windows.App.Features.Proxy;
using Xunit;

namespace Omni.Windows.App.Tests;

/// The «Прокси» section's words for the core's states.
public sealed class ProxyTextsTests
{
    [Fact]
    public void every_session_state_says_where_it_stopped_in_the_users_words()
    {
        Assert.Equal("Подключено", ProxySectionControl.ClientStateText("connected", null));
        Assert.Equal("Владелец отклонил запрос", ProxySectionControl.ClientStateText("declined", null));
        Assert.Equal("Доступ ещё не выдан", ProxySectionControl.ClientStateText("no_grant", null));
        Assert.Equal("Потерян маршрут до устройства", ProxySectionControl.ClientStateText("lost", "timed out"));
        Assert.Equal("Не удалось подключиться: no link", ProxySectionControl.ClientStateText("failed", "no link"));
        Assert.Equal("Не удалось подключиться", ProxySectionControl.ClientStateText("something new", null));
    }

    [Fact]
    public void a_device_is_named_by_its_owner_or_as_ours()
    {
        Assert.Equal("Аня · Ноутбук", ProxySectionControl.DeviceTitle("Аня", "Ноутбук"));
        Assert.Equal("Моё · ПК", ProxySectionControl.DeviceTitle(null, "ПК"));
        Assert.Equal("без вопроса", ProxySectionControl.ModeText("unattended"));
        Assert.Equal("спрашивать", ProxySectionControl.ModeText("ask"));
        Assert.Equal(" · доступ без вопроса", ProxySectionControl.OfferText("unattended"));
        Assert.Equal(" · доступ не выдан", ProxySectionControl.OfferText(null));
    }
}
