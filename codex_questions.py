"""Share outstanding native Codex questions between the worker and its callers."""
from contextlib import contextmanager
import hashlib
import json
import re

import bridge
from wevia_platform import fcntl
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


def dashboard_rows(target, record, items):
    device = (record.get('execution_device') or {}).get('name')
    for item in items:
        yield {'id': item['id'], 'task_id': target.name, 'questions': item['questions'],
               'blocking': item['blocking'], 'device': device,
               **({'approval_details': item['details']} if 'approval' in item else {})}


def handoff(target, stage, ticket, result, *, owner_record=None):
    result['taskId'] = ticket
    with locked(target):
        marker = target / ('handoff-' + stage + '.json')
        question = wb.read(marker)
        if question is None and result['status'] == 'working' and result['resultType'] != 'task':
            # Never use local files as a fallback for an unavailable owner.
            items = pending(target) if owner_record is None else owner_record.get('pending', [])
            question = next((item for item in items if not dashboard_only(item)), None)
            if question:
                identifier = question_id(question.get('id'))
                issued = target / ('issued-' + identifier + '.json')
                if not issued.is_file():
                    bridge.save(issued, {'id': identifier})
                bridge.save(marker, question)
            elif items:
                result['statusMessage'] = ('Codex 有待回答的问题，请在协作台的当前会话查看' if owner_record is None else
                                           'Codex 有待审批或私密问题，请在协作台处理，或使用明确授权的 respond_to_task')
    if question:
        payload = {'state': 'question', 'task_id': target.name, 'request_id': question['id'],
                   'questions': question['questions']}
        result.pop('error', None)
        result.update(status='completed', statusMessage='Codex 已提出问题',
                      result={'resultType': 'complete', 'isError': False, 'content': [
                          {'type': 'text', 'text': json.dumps(payload, ensure_ascii=False)}]})
    return result


def answer(target, identifier, answers, *, mcp=False):
    destination = response_path(target, identifier)
    with locked(target):
        receipt = target / ('issued-' + identifier + '.json')
        try:
            issued = json.loads(receipt.read_bytes())
            if not isinstance(issued, dict):
                raise ValueError('Codex 提问记录无效')
        except FileNotFoundError:
            if mcp:
                raise ValueError('当前会话中没有该 Codex 任务') from None
            issued = None
        committed = issued.get('answer_key') if issued is not None else None
        if committed is not None and committed != answer_key(answers):
            return False
        item = next((row for row in pending(target) if row['id'] == identifier), None)
        if item is None or wb.read(target / 'status.json', {}).get('status') != 'working':
            return mcp and committed is not None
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
        # The worker may consume the answer immediately. Pin the key first.
        if issued is not None and committed is None:
            bridge.save(receipt, {'id': identifier, 'answer_key': answer_key(answers)})
        bridge.save(destination, payload)
        return True
