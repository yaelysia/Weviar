"""Bridge native MCP routing to the node's device and pairing lookups."""
import ctypes
import json
from urllib.error import HTTPError

import wevia_native_system as native


_CALLBACK = ctypes.CFUNCTYPE(ctypes.c_void_p, ctypes.c_char_p)


@native.bind_once
def _bind(lib):
    native.declare(lib.wevia_capabilities_rpc, ctypes.c_char_p, _CALLBACK, restype=ctypes.c_void_p)


def dispatch(lib, node, request, version, route=None, bearer=None):
    retained = None
    raised = None

    @_CALLBACK
    def host(data):
        nonlocal retained, raised
        try:
            params = json.loads(data)
            if params['op'] == 'devices':
                value = node.device_capabilities()
            elif params['op'] == 'component_url':
                options = {'binding': True} if params.get('binding') else {}
                value = node.component_url(params['device'], params['capability'], **options)
            else:
                raise ValueError('未知节点能力。')
            result = {'value': value}
        except (ValueError, OSError, RuntimeError, KeyError, TypeError) as error:
            result = {'error': str(error)}
        except BaseException as error:
            raised = error
            return None
        retained = ctypes.create_string_buffer(json.dumps(result).encode())
        return ctypes.addressof(retained)

    data = json.dumps({'request': request, 'version': version, 'route': route, 'bearer': bearer}).encode()
    result = native.read_json(_bind(lib), 'wevia_capabilities_rpc', data, host)
    if raised is not None:
        raise raised
    if 'reply' in result:
        return result['reply']
    if 'permission' in result:
        raise PermissionError('原生会话凭证无效')
    if 'status' in result:
        raise HTTPError('/mcp/' + (route or ''), result['status'], result['reason'], {}, None)
    raise ValueError(result['error'])
