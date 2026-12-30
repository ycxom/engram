"""Split a pre-v22 config into v23 server settings and private, adapter-side rules.

Run offline before upgrading. Neither input is edited. Treat both outputs as
private. Review the rules in the trusted adapter before enabling its new calls.
"""

import argparse
import json
import os
from contextlib import closing
from pathlib import Path
import sqlite3


class ConflictingSettings(ValueError):
    pass


def rename_setting(obj, old, new):
    if old in obj:
        if new in obj:
            raise ConflictingSettings(f'配置中同时存在 {old} 和 {new}，请在原配置副本中仅保留一项')
        obj[new] = obj.pop(old)


def take(obj, names):
    return {key: obj.pop(key) for key in names if key in obj}


def profile_targets(snapshot, base):
    with closing(sqlite3.connect(snapshot.resolve().as_uri() + '?mode=ro', uri=True)) as db:
        db.execute('PRAGMA trusted_schema=OFF')
        version = db.execute('PRAGMA user_version').fetchone()[0]
        if not 15 <= version <= 21:
            raise ValueError('需要 v15 至 v21 的升级前数据库副本')
        automatic = 'automatic' if version >= 19 else '0'
        rows = db.execute(f'SELECT target_id,clients,mcp,{automatic} FROM person_profiles WHERE base=?', (base,))
        return {key: dict(clients=json.loads(clients), mcp=bool(mcp), automatic=bool(auto))
                for key, clients, mcp, auto in rows}


def separate(server, snapshot):
    base = server.get('namespace', 'default')
    http = server.setdefault('http', {})
    settings = server.setdefault('settings', {})
    rename_setting(settings, 'astrbot', 'conversation')
    rename_setting(settings.get('body', {}), 'astrbot_bytes', 'conversation_bytes')
    profiles = take(settings.get('profiles', {}), (
        'auto_clients', 'auto_mcp', 'inject_clients', 'inject_mcp',
        'learn_private', 'learn_group', 'inject_private', 'inject_group', 'scene_rules'))
    # In v21 this runtime switch was also a condition on reading automatic profiles.
    profiles['auto_create'] = settings.get('profiles', {}).get('auto_create', False)
    social = settings.get('social', {})
    sharing = take(social, ('enabled', 'grants'))
    sharing['bindings'] = {}
    for binding in social.get('bindings', []):
        item = take(binding, ('owner', 'memory_refs'))
        item.update({k: binding[k] for k in ('client', 'adapter', 'conversation', 'persona', 'sender',
                                             'person', 'conversation_kind') if k in binding})
        sharing['bindings'][binding['id']] = item
    tokens = http.setdefault('adapter_tokens', [])
    legacy = http.pop('tyxo_history', {})
    for field, name in [('astrbot_token', '机器人接入'), ('tyxo_token', '历史记忆接入')]:
        key = http.pop(field, None)
        if key is not None:
            entry = dict(name=name, token=key)
            if field == 'tyxo_token':
                entry['history_sources'] = [source for flag, source in (
                    ('astrbot_current', 'AstrBot-current'), ('napcat_legacy', 'NapCat-legacy')) if legacy.get(flag)]
            tokens.append(entry)
    adapters = {}
    for entry in tokens:
        name = entry['name']
        if not name or name.strip() != name or name in adapters:
            raise ValueError('请先在配置副本中修正空白或重复的接入名称，再迁移')
        adapters[name] = take(entry, ('history_sources', 'all_history_sources', 'linked_history_only',
                                      'history_semantic', 'recognition_providers',
                                      'group_recognition_adapters', 'identity_inference'))
        if set(entry) != {'name', 'token'}:
            raise ValueError('发现未知的接入字段，请核对原配置')
    return dict(namespace=base, adapters=adapters, profiles=profiles,
                targets=profile_targets(snapshot, base) if snapshot else None,
                accounts=settings.pop('accounts', {}), social=sharing)


def save_new(path, value):
    with path.open('x', encoding='utf-8') if os.name == 'nt' else os.fdopen(
            os.open(path, os.O_CREAT | os.O_WRONLY | os.O_EXCL, 0o600), 'w', encoding='utf-8') as out:
        json.dump(value, out, ensure_ascii=False, indent=2)
        out.write('\n')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for field in ('original', 'server', 'rules'):
        parser.add_argument(field, type=Path)
    parser.add_argument('--db', type=Path, help='升级前的 v15–v21 SQLite 快照，仅导出画像 ID 与旧读取设置')
    args = parser.parse_args()
    if args.server.resolve() == args.rules.resolve() or any(p.exists() for p in (args.server, args.rules)):
        parser.error('请指定两个不同且尚不存在的输出文件')
    try:
        server = json.loads(args.original.read_text(encoding='utf-8-sig'))
        rules = separate(server, args.db)
        if args.original.resolve().parent != args.server.resolve().parent:
            db = Path(server.get('db', 'engram.sqlite3'))
            if not db.is_absolute() and str(db) != ':memory:':
                server['db'] = str((args.original.resolve().parent / db).resolve())
        save_new(args.rules, rules)
        save_new(args.server, server)
    except ConflictingSettings as error:
        parser.error(str(error))
    except (ValueError, KeyError, AttributeError, TypeError, OSError, sqlite3.Error) as error:
        parser.error(f'无法拆分配置，请检查配置格式、数据库版本和输出目录。{type(error).__name__}')
    print('已分离配置，原文件未改动。新服务配置含密钥，仅限可信模块使用。')
    print('同一实例的模块可以按 ID 读取画像或指定任意历史来源。请在各模块应用规则后再切换服务。')
    if not args.db:
        print('未提供数据库快照，未导出逐人读取设置。参考接入模块将保持画像读取关闭。')


if __name__ == '__main__':
    main()
