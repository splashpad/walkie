"""Validate operator-supplied relay addresses once at startup."""
import ipaddress
import json
import os
import re
from urllib.parse import urlsplit


def normalize(value):
    if not isinstance(value, str) or len(value) > 256 or not re.fullmatch(r'[a-zA-Z0-9:/._\[\]-]+', value):
        raise ValueError('Invalid relay URL')
    url = urlsplit(value)
    host = url.hostname
    if (not host or not re.fullmatch(r'(?:\[[0-9a-fA-F:._]+\]|[a-zA-Z0-9._-]+)(?::[0-9]+)?', url.netloc)
            or url.port == 0 or any(part in ('.', '..') for part in url.path.split('/'))):
        raise ValueError('Invalid relay host, port or path')
    if url.scheme != 'https':
        if (url.scheme != 'http' or not ipaddress.ip_address(host).is_loopback
                or not ipaddress.ip_address(os.getenv('WALKIE_HOST', '127.0.0.1')).is_loopback):
            raise ValueError('HTTP relays require loopback mode')
    if ':' in host:
        host = f'[{ipaddress.IPv6Address(host)}]'
    port = f':{url.port}' if url.port not in (None, 443 if url.scheme == 'https' else 80) else ''
    result = f"{url.scheme}://{host}{port}{url.path.rstrip('/')}/"
    if len(result) > 256:
        raise ValueError('Relay URL too long')
    return result


def configured_relays():
    origin = os.getenv('WALKIE_PUBLIC_ORIGIN', '').rstrip('/')
    if origin and urlsplit(origin).path:
        raise ValueError('WALKIE_PUBLIC_ORIGIN requires a bare origin')
    own = normalize(origin + '/iroh/') if origin else '/iroh/'
    aliases = os.getenv('WALKIE_RELAY_PUBLIC_URLS', '').strip()
    trusted = [normalize(s.strip()) for s in aliases.split(',')] if aliases else [own]
    embedded = os.getenv('WALKIE_EMBEDDED_RELAY') == '1'
    raw = os.getenv('WALKIE_RELAY_URLS', '').strip()
    if not raw:
        if not embedded:
            return []
        return [dict(url=trusted[0], quic_port=None, use_auth=True)]
    entries = json.loads(raw) if raw.startswith('[') else [
        {'url': s.strip()} for s in raw.split(',')]
    if len(entries) > 4:
        raise ValueError('At most four relays allowed')
    result = []
    for entry in entries:
        if not isinstance(entry, dict):
            raise ValueError('Expected relay configuration object')
        url = normalize(entry.get('url'))
        port = entry.get('quic_port')
        auth = entry.get('use_auth', url in trusted or url == own)
        if port is not None and (type(port) is not int or not 1 <= port <= 65535):
            raise ValueError('Invalid relay QUIC port')
        if type(auth) is not bool or (auth and url not in trusted):
            raise ValueError('Authenticated relay URL must be in WALKIE_RELAY_PUBLIC_URLS or its default V3 allowlist')
        if (embedded or aliases) and not auth and url in trusted:
            raise ValueError('Embedded relay URL requires use_auth=true')
        if any(r['url'] == url for r in result):
            raise ValueError('Duplicate relay URL')
        result.append(dict(url=url, quic_port=port, use_auth=auth))
    return result
