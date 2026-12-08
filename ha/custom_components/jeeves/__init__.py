"""Jeeves: a self-hosted personal assistant as an Assist conversation agent.

Pair it with "Prefer handling commands locally" in the Assist pipeline: Home
Assistant keeps its fast local intents, and everything else goes to Jeeves.
"""

from __future__ import annotations

from homeassistant.config_entries import ConfigEntry
from homeassistant.const import Platform
from homeassistant.core import HomeAssistant
from homeassistant.helpers.aiohttp_client import async_get_clientsession

from .api import JeevesClient
from .const import CONF_TOKEN, CONF_URL

PLATFORMS = [Platform.CONVERSATION]

type JeevesConfigEntry = ConfigEntry[JeevesClient]


async def async_setup_entry(hass: HomeAssistant, entry: JeevesConfigEntry) -> bool:
    """Set up Jeeves from a config entry."""
    entry.runtime_data = JeevesClient(
        async_get_clientsession(hass), entry.data[CONF_URL], entry.data[CONF_TOKEN]
    )
    await hass.config_entries.async_forward_entry_setups(entry, PLATFORMS)
    return True


async def async_unload_entry(hass: HomeAssistant, entry: JeevesConfigEntry) -> bool:
    """Unload a config entry."""
    return await hass.config_entries.async_unload_platforms(entry, PLATFORMS)
