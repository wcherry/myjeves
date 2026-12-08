"""The Jeeves conversation agent.

Each utterance goes to Jeeves's `/api/ask`. When Jeeves needs approval it
asks "... Allow it?"; the question keeps the conversation open, and a yes
or no answers the confirmation through `/api/confirmations/{id}`.
"""

from __future__ import annotations

import logging
import re
from typing import Literal

from homeassistant.components import conversation
from homeassistant.const import MATCH_ALL
from homeassistant.core import HomeAssistant
from homeassistant.helpers.entity_platform import AddConfigEntryEntitiesCallback

from . import JeevesConfigEntry
from .api import JeevesError
from .const import CONVERSATION, DOMAIN, NO_WORDS, YES_WORDS

_LOGGER = logging.getLogger(__name__)

PARALLEL_UPDATES = 0


async def async_setup_entry(
    hass: HomeAssistant,
    entry: JeevesConfigEntry,
    async_add_entities: AddConfigEntryEntitiesCallback,
) -> None:
    """Set up the Jeeves conversation agent."""
    async_add_entities([JeevesAgent(entry)])


def yes_or_no(text: str) -> bool | None:
    """True for yes, False for no, None if it's neither."""
    words = re.sub(r"[^\w' ]+", " ", text.lower()).split()
    phrase = " ".join(words)
    if not words:
        return None
    for candidate in (phrase, " ".join(words[:2]), words[0]):
        if candidate in YES_WORDS:
            return True
        if candidate in NO_WORDS:
            return False
    return None


class JeevesAgent(conversation.ConversationEntity, conversation.AbstractConversationAgent):
    """Sends what Assist didn't handle to Jeeves."""

    _attr_has_entity_name = True
    _attr_name = None
    # Jeeves controls the home itself (through its own HA connection).
    _attr_supported_features = conversation.ConversationEntityFeature.CONTROL

    def __init__(self, entry: JeevesConfigEntry) -> None:
        """Initialize the agent."""
        self.entry = entry
        self._attr_unique_id = entry.entry_id
        self._attr_device_info = {
            "identifiers": {(DOMAIN, entry.entry_id)},
            "name": "Jeeves",
            "manufacturer": "myjeves",
            "entry_type": "service",
        }
        # HA conversation id -> Jeeves confirmation id awaiting a yes or no.
        self._pending: dict[str, int] = {}

    @property
    def supported_languages(self) -> list[str] | Literal["*"]:
        """Jeeves answers in whatever language it is asked in."""
        return MATCH_ALL

    async def _async_handle_message(
        self,
        user_input: conversation.ConversationInput,
        chat_log: conversation.ChatLog,
    ) -> conversation.ConversationResult:
        """Ask Jeeves, or answer the confirmation it is waiting on."""
        client = self.entry.runtime_data
        key = chat_log.conversation_id
        try:
            pending = self._pending.pop(key, None)
            if pending is not None:
                decision = yes_or_no(user_input.text)
                if decision is None:
                    self._pending[key] = pending
                    reply = {"text": "Please say yes or no. Allow it?"}
                else:
                    reply = await client.answer(pending, decision)
            else:
                reply = await client.ask(user_input.text, CONVERSATION)
        except JeevesError as err:
            _LOGGER.warning("Jeeves request failed: %s", err)
            reply = {"text": f"Sorry, I couldn't reach Jeeves. {err}"}

        if reply.get("status") == "needs_confirmation":
            self._pending[key] = int(reply["confirmation"]["id"])
        text = str(reply.get("text") or "Done.").strip()

        chat_log.async_add_assistant_content_without_tools(
            conversation.AssistantContent(agent_id=user_input.agent_id, content=text)
        )
        # Speaks the text; a reply ending in "?" keeps the conversation open.
        return conversation.async_get_result_from_chat_log(user_input, chat_log)
