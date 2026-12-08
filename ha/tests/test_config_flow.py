"""The setup form checks the URL and token against Jeeves."""

from homeassistant import config_entries
from homeassistant.core import HomeAssistant
from homeassistant.data_entry_flow import FlowResultType

from custom_components.jeeves.const import DOMAIN

from .conftest import TOKEN, URL


async def _start(hass: HomeAssistant):
    return await hass.config_entries.flow.async_init(
        DOMAIN, context={"source": config_entries.SOURCE_USER}
    )


async def test_creates_entry(hass: HomeAssistant, base, aioclient_mock) -> None:
    aioclient_mock.get(f"{URL}/api/confirmations", json={"confirmations": []})
    flow = await _start(hass)
    assert flow["type"] is FlowResultType.FORM
    result = await hass.config_entries.flow.async_configure(
        flow["flow_id"], {"url": URL + "/", "token": f" {TOKEN} "}
    )
    assert result["type"] is FlowResultType.CREATE_ENTRY
    assert result["data"] == {"url": URL, "token": TOKEN}
    assert aioclient_mock.mock_calls[0][3]["Authorization"] == f"Bearer {TOKEN}"


async def test_errors(hass: HomeAssistant, base, aioclient_mock) -> None:
    flow = await _start(hass)
    result = await hass.config_entries.flow.async_configure(
        flow["flow_id"], {"url": URL, "token": "my dashboard password"}
    )
    assert result["errors"] == {"token": "invalid_token"}

    aioclient_mock.get(f"{URL}/api/confirmations", status=401)
    result = await hass.config_entries.flow.async_configure(
        flow["flow_id"], {"url": URL, "token": TOKEN}
    )
    assert result["errors"] == {"token": "invalid_auth"}

    aioclient_mock.clear_requests()
    aioclient_mock.get(f"{URL}/api/confirmations", exc=TimeoutError)
    result = await hass.config_entries.flow.async_configure(
        flow["flow_id"], {"url": URL, "token": TOKEN}
    )
    assert result["errors"] == {"base": "cannot_connect"}

    result = await hass.config_entries.flow.async_configure(
        flow["flow_id"], {"url": "jeeves.lan:8080", "token": TOKEN}
    )
    assert result["errors"] == {"url": "invalid_url"}
