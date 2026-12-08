"""Config flow: the Jeeves URL and an API token from its dashboard."""

from __future__ import annotations

from typing import Any

import voluptuous as vol

from homeassistant.config_entries import ConfigFlow, ConfigFlowResult
from homeassistant.helpers.aiohttp_client import async_get_clientsession

from .api import JeevesAuthError, JeevesClient, JeevesError
from .const import CONF_TOKEN, CONF_URL, DOMAIN

SCHEMA = vol.Schema(
    {
        vol.Required(CONF_URL, default="http://jeeves.lan:8080"): str,
        vol.Required(CONF_TOKEN): str,
    }
)


class JeevesConfigFlow(ConfigFlow, domain=DOMAIN):
    """Handle a config flow for Jeeves."""

    VERSION = 1

    async def async_step_user(
        self, user_input: dict[str, Any] | None = None
    ) -> ConfigFlowResult:
        """Ask for the URL and token, and check them."""
        errors: dict[str, str] = {}
        if user_input is not None:
            url = user_input[CONF_URL].strip().rstrip("/")
            token = user_input[CONF_TOKEN].strip()
            await self.async_set_unique_id(url)
            self._abort_if_unique_id_configured()
            if not url.startswith(("http://", "https://")):
                errors[CONF_URL] = "invalid_url"
            elif not token.startswith("jvs_"):
                errors[CONF_TOKEN] = "invalid_token"
            else:
                client = JeevesClient(async_get_clientsession(self.hass), url, token)
                try:
                    await client.check()
                except JeevesAuthError:
                    errors[CONF_TOKEN] = "invalid_auth"
                except JeevesError:
                    errors["base"] = "cannot_connect"
                else:
                    return self.async_create_entry(
                        title="Jeeves", data={CONF_URL: url, CONF_TOKEN: token}
                    )
        return self.async_show_form(
            step_id="user",
            data_schema=self.add_suggested_values_to_schema(SCHEMA, user_input),
            errors=errors,
        )
