"""Use the packaged task worker's durable state directly from the Claude adapter."""
import ctypes
from functools import lru_cache
import json
from pathlib import Path

import wevia_native_system as native

Running = ctypes.CFUNCTYPE(ctypes.c_int, ctypes.c_char_p)


@lru_cache(maxsize=1)
def bind(lib):
    lib.wevia_codex_tasks.argtypes = (ctypes.c_char_p, Running)
    lib.wevia_codex_tasks.restype = ctypes.c_void_p
    lib.wevia_codex_catalog.argtypes = (ctypes.c_char_p, ctypes.c_size_t)
    lib.wevia_codex_catalog.restype = ctypes.c_void_p
    return lib


def library():
    lib = native.library()
    return lib if lib is not None and hasattr(lib, 'wevia_codex_tasks') else None


def run(lib, route, op, ticket=None, **options):
    import workbench as wb
    base = wb.runtime_folder(route) / 'codex-tasks'
    request = {'base': str(base), 'session': wb.state(route).get('session_id'),
               'op': op, 'ticket': ticket, **options}
    errors = []

    @Running
    def managed_running(raw):
        try:
            import wevia_process
            return int(wevia_process.call('process-status', Path(raw.decode()))['running'])
        except Exception as error:
            errors.append(error)
            return -1

    result = native.read_json(bind(lib), 'wevia_codex_tasks', json.dumps(request).encode(), managed_running)
    if errors:
        raise errors[0]
    if 'error' in result:
        raise ValueError(result['error'])
    return result['value']


def project_catalog(data):
    """Cache just the immutable JSON projection delivered to model-list callers."""
    lib = library()
    if lib is None:
        fields = ('slug', 'display_name', 'default_reasoning_level', 'supported_reasoning_levels', 'input_modalities')
        rows = [{key: model[key] for key in fields if key in model}
                for model in json.loads(data)['models'] if model.get('visibility') == 'list']
        return json.dumps(rows, ensure_ascii=False, separators=(',', ':')).encode()
    ptr = bind(lib).wevia_codex_catalog(data, len(data))
    if not ptr:
        raise RuntimeError('无法读取 Codex 模型目录')
    try:
        rows = ctypes.string_at(ptr)
    finally:
        lib.wevia_system_free(ptr)
    if rows.startswith(b'{'):
        raise ValueError(json.loads(rows)['error'])
    return rows
