"""Assist hands sentences to Jeeves and relays yes/no confirmations."""

import pytest

from homeassistant.components import conversation
from homeassistant.core import Context, HomeAssistant
from homeassistant.helpers import entity_registry as er

from custom_components.jeeves.conversation import yes_or_no

from .conftest import URL

AGENT = "conversation.jeeves"


async def converse(hass: HomeAssistant, text: str, conversation_id: str | None = None):
    result = await conversation.async_converse(
        hass, text, conversation_id, Context(), language="en", agent_id=AGENT
    )
    return result


def speech(result) -> str:
    return result.response.speech["plain"]["speech"]


@pytest.mark.parametrize(
    ("text", "expected"),
    [
        ("Yes", True), ("yes please", True), ("Go ahead.", True), ("OK", True),
        ("No", False), ("no thanks", False), ("Don't.", False), ("cancel", False),
        ("what is it?", None), ("", None),
    ],
)
def test_yes_or_no(text: str, expected: bool | None) -> None:
    assert yes_or_no(text) is expected


async def test_agent_is_registered(hass: HomeAssistant, entry) -> None:
    assert er.async_get(hass).async_get(AGENT) is not None
    assert hass.states.get(AGENT) is not None


async def test_answer_is_spoken(hass: HomeAssistant, entry, aioclient_mock) -> None:
    aioclient_mock.post(
        f"{URL}/api/ask",
        json={"job_id": "j1", "kind": "interactive", "status": "completed",
              "text": "Your print finishes at 4:10."},
    )
    result = await converse(hass, "When is my print done?")
    assert speech(result) == "Your print finishes at 4:10."
    assert result.continue_conversation is False
    body = aioclient_mock.mock_calls[0][2]
    assert body == {"prompt": "When is my print done?", "conversation": "assist", "voice": True}


async def test_confirmation_by_voice(hass: HomeAssistant, entry, aioclient_mock) -> None:
    aioclient_mock.post(
        f"{URL}/api/ask",
        json={"job_id": "j1", "kind": "interactive", "status": "needs_confirmation",
              "text": "I need your OK to calendar delete event (id: e1). Allow it?",
              "confirmation": {"id": 7, "tool": "calendar_delete_event",
                               "class": "destructive", "summary": "calendar delete event (id: e1)"}},
    )
    aioclient_mock.post(
        f"{URL}/api/confirmations/7",
        json={"job_id": "j1", "kind": "interactive", "status": "completed",
              "text": "Deleted the dentist appointment."},
    )
    first = await converse(hass, "Delete my dentist appointment")
    assert speech(first).endswith("Allow it?")
    assert first.continue_conversation is True

    unclear = await converse(hass, "hmm, which one?", first.conversation_id)
    assert speech(unclear) == "Please say yes or no. Allow it?"
    assert unclear.continue_conversation is True

    done = await converse(hass, "Yes, go ahead", first.conversation_id)
    assert speech(done) == "Deleted the dentist appointment."
    assert done.continue_conversation is False
    confirm_calls = [c for c in aioclient_mock.mock_calls if str(c[1]).endswith("/confirmations/7")]
    assert confirm_calls[0][2] == {"allow": True}
    assert len([c for c in aioclient_mock.mock_calls if str(c[1]).endswith("/api/ask")]) == 1


async def test_decline_and_expired(hass: HomeAssistant, entry, aioclient_mock) -> None:
    aioclient_mock.post(
        f"{URL}/api/ask",
        json={"status": "needs_confirmation", "text": "I need your OK to unlock. Allow it?",
              "confirmation": {"id": 8}},
    )
    aioclient_mock.post(f"{URL}/api/confirmations/8", status=404,
                        json={"error": "no such confirmation", "text": "That one expired."})
    first = await converse(hass, "Unlock the door")
    result = await converse(hass, "no", first.conversation_id)
    assert speech(result) == "That one expired."
    assert aioclient_mock.mock_calls[-1][2] == {"allow": False}


async def test_jeeves_unreachable(hass: HomeAssistant, entry, aioclient_mock) -> None:
    aioclient_mock.post(f"{URL}/api/ask", exc=TimeoutError)
    result = await converse(hass, "What's on today?")
    assert speech(result).startswith("Sorry, I couldn't reach Jeeves.")
