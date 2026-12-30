"""Optional single-process bot policy. No Engram dependency, network calls or delivery."""

import time
from threading import Lock


class Conversation:
    """Keep one instance per bot room and persona, shared by its reply workers."""

    def __init__(self, *, clock=time.time, room_seconds=60):
        self._clock = clock
        self._room_seconds = room_seconds
        self._room_until = 0
        self._personal = {}
        self._lock = Lock()

    def eligible(self, sender, intent, preferences, *, relevant, busy, reserve,
                 schedule=None, consent_revision=None):
        """Check locally. Pass reserve=True once, just before claiming or interjecting.

        For proactive contact look up consent_revision in the bot's own records
        for this sender, room, episode_id and schedule revision. It is the
        preference revision at the time of explicit consent, never a default
        copied from the current read. A preference change requires fresh consent.
        """
        if relevant is not True or busy is not False or not sender or not preferences:
            return False
        if intent == 'interject':
            if schedule is not None or preferences.get('allow_interjections') is not True:
                return False
        elif intent in ('resume', 'proactive'):
            if not schedule or schedule.get('status') != 'open':
                return False
            if intent == 'proactive' and (
                preferences.get('allow_proactive') is not True
                or schedule.get('proactive') is not True
                or type(consent_revision) is not int or consent_revision < 1
                or consent_revision != preferences.get('revision')
            ):
                return False
        else:
            return False

        with self._lock:
            now = self._clock()
            if schedule and not schedule['due_at'] <= now < schedule['expires_at']:
                return False
            if now < max(preferences['quiet_until'], self._room_until, self._personal.get(sender, 0)):
                return False
            if reserve:
                self._personal = {k: end for k, end in self._personal.items() if end > now}
                self._personal[sender] = now + preferences['cooldown_seconds']
                if intent != 'resume':
                    self._room_until = now + self._room_seconds
            return True
