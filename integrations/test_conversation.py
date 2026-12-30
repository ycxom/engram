"""Run with python -m unittest discover -s integrations -p test_conversation.py."""

import unittest
from concurrent.futures import ThreadPoolExecutor

if __package__:
    from .conversation import Conversation
else:
    from conversation import Conversation


class ConversationTest(unittest.TestCase):
    def setUp(self):
        self.now = 100
        self.room = Conversation(clock=lambda: self.now)
        self.prefs = dict(allow_interjections=False, allow_proactive=False, quiet_until=0,
                          cooldown_seconds=90, revision=1)
        self.topic = dict(episode_id='exam', revision=1, status='open', due_at=100,
                          expires_at=300, proactive=False)

    def check(self, intent='resume', sender='7', **overrides):
        args = dict(relevant=True, busy=False, reserve=False,
                    schedule=None if intent == 'interject' else self.topic)
        args.update(overrides)
        return self.room.eligible(sender, intent, self.prefs, **args)

    def test_scene_and_defaults(self):
        self.assertTrue(self.check())
        self.assertFalse(self.check('unknown'))
        self.assertFalse(self.check('interject'))
        self.assertFalse(self.check('proactive'))
        self.assertFalse(self.check(busy=True))
        self.assertFalse(self.check(relevant=False))
        self.assertFalse(self.check(busy=None))
        self.prefs['quiet_until'] = 101
        self.assertFalse(self.check())
        self.now = 101
        self.assertTrue(self.check())

    def test_schedule(self):
        self.prefs['allow_interjections'] = True
        self.assertFalse(self.check('interject', schedule=self.topic))
        self.assertFalse(self.check(schedule=None))
        self.assertFalse(self.check(schedule=dict(self.topic, status='claimed')))
        self.assertFalse(self.check(schedule=dict(self.topic, due_at=101)))
        self.now = 300
        self.assertFalse(self.check())

    def test_proactive_opt_in_does_not_survive_revocation(self):
        self.prefs['allow_proactive'] = True
        self.assertFalse(self.check('proactive', consent_revision=1))
        self.topic['proactive'] = True
        self.assertFalse(self.check('proactive'))
        self.assertTrue(self.check('proactive', consent_revision=1))
        self.prefs.update(allow_proactive=False, revision=2)
        self.assertFalse(self.check('proactive', consent_revision=2))
        self.prefs.update(allow_proactive=True, revision=3)
        self.assertFalse(self.check('proactive', consent_revision=1))
        self.assertTrue(self.check('proactive', consent_revision=3))

    def test_resuming_only_consumes_personal_cooldown(self):
        self.assertTrue(self.check())
        self.assertTrue(self.check(reserve=True))
        self.assertFalse(self.check())
        self.assertTrue(self.check(sender='8'))
        self.now += 90
        self.assertTrue(self.check())

    def test_concurrent_interjections_share_room_cooldown(self):
        self.prefs['allow_interjections'] = True
        with ThreadPoolExecutor(8) as pool:
            won = list(pool.map(lambda i: self.check('interject', str(i), reserve=True), range(8)))
        self.assertEqual(sum(won), 1)
        self.assertFalse(self.check('interject', 'other'))
        self.now += 60
        self.assertTrue(self.check('interject', 'other'))
        self.assertFalse(self.check('interject', str(won.index(True))))


if __name__ == '__main__':
    unittest.main()
