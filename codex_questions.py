"""Share outstanding native Codex questions between the worker and its callers."""
from contextlib import contextmanager
try:
    import fcntl
except ModuleNotFoundError:
    import wevia_windows_lock as fcntl
import hashlib
import json
import re

import bridge
import workbench as wb


def pending(target):
    return [item for item in wb.read(target / 'questions.json', [])
            if not response_path(target, item['id']).exists()]


def dashboard_only(item):
    return 'approval' in item or any(q.get('isSecret') for q in item['questions'])


def question_id(identifier):
    if not isinstance(identifier, str) or not re.fullmatch(r'[0-9a-f]{32}', identifier):
        raise ValueError('无效的 Codex 提问 ID')
    return identifier


def response_path(target, identifier):
    return target / ('answer-' + question_id(identifier) + '.json')


@contextmanager
def locked(target):
    with (target / 'answers.lock').open('a') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        yield


def answer_key(answers):
    return hashlib.sha256(json.dumps(answers, sort_keys=True, ensure_ascii=True).encode()).hexdigest()


def answer(target, identifier, answers, *, mcp=False):
    destination = response_path(target, identifier)
    with locked(target):
        item = next((row for row in pending(target) if row['id'] == identifier), None)
        if item is None or wb.read(target / 'status.json', {}).get('status') != 'working':
            return False
        questions = item['questions']
        if mcp and dashboard_only(item):
            raise ValueError('此提问需要在协作台回答')
        if answers is None:
            values = {}
        else:
            if not isinstance(answers, dict) or set(answers) != {q['id'] for q in questions}:
                raise ValueError('请回答 Codex 提出的每个问题')
            for question in questions:
                value = answers[question['id']]
                options = [option['label'] for option in question.get('options') or []]
                if not isinstance(value, str) or not value.strip() or (options and not question.get('isOther') and value not in options):
                    raise ValueError('回答不符合问题要求：' + question['question'])
            values = {key: {'answers': [value]} for key, value in answers.items()}
        if 'approval' in item:
            choices = item['approval']
            payload = choices['skip'] if answers is None else choices['responses'][answers['decision']]
        else:
            payload = {'answers': values}
        bridge.save(destination, payload)
        receipt = target / ('issued-' + identifier + '.json')
        if receipt.is_file():
            bridge.save(receipt, {'id': identifier, 'answer_key': answer_key(answers)})
        return True
