"""Exercise the shipped migration executable against a disposable server."""
import json
import subprocess


def roundtrip(binary, sql, port, work, env):
    """Export and restore typed data in every format, including INSERT fallback."""
    work.mkdir()
    database = 'release_migration'
    sql(f'CREATE DATABASE {database};'
        f'CREATE TABLE {database}.items(id BIGINT PRIMARY KEY, label VARCHAR(128), '
        'amount DECIMAL(20,4), payload VARBINARY(32), doc JSON, KEY label_idx(label));'
        f'INSERT INTO {database}.items VALUES '
        "(1,'测试,quoted\"',12.3456,X'00FF10','{\"ok\":true}'),"
        "(2,'',-0.0001,X'',NULL),(3,NULL,NULL,NULL,'[1,2,3]');")
    query = f'SELECT id,HEX(label),amount,HEX(payload),doc FROM {database}.items ORDER BY id'
    expected = sql(query).strip()
    runtime = dict(env, WB_REPLICATION_PASSWORD='root')
    # Distinguish this executable's counters from server/client counters.
    if 'LLVM_PROFILE_FILE' in runtime:
        from pathlib import Path
        runtime['LLVM_PROFILE_FILE'] = str(
            Path(runtime['LLVM_PROFILE_FILE']).with_name('replication-%m-%p.profraw'))

    def invoke(command, directory, *flags, success=True):
        result = subprocess.run([str(binary), command, '-h', '127.0.0.1', '-P', str(port),
                                 '-u', 'root', '--dir', str(directory), '--threads', '2', *flags],
                                env=runtime, cwd=work, capture_output=True, text=True,
                                encoding='utf-8', timeout=180)
        if success and result.returncode:
            raise RuntimeError(f'migration {command}: {result.stdout}\n{result.stderr}')
        return result

    reports = []
    for fmt in ('csv', 'sql', 'parquet'):
        directory = work / fmt
        invoke('dump', directory, '-D', database, '--format', fmt, '--chunk-rows', '2',
               '--users', 'none')
        manifest = json.loads((directory / 'manifest.json').read_text(encoding='utf-8'))
        if sum(part['rows'] for part in manifest['parts']) != 3:
            raise RuntimeError(f'migration {fmt}: dump row count mismatch')
        sql(f'DROP DATABASE {database}')
        invoke('load', directory)
        invoke('verify', directory)
        if sql(query).strip() != expected:
            raise RuntimeError(f'migration {fmt}: typed roundtrip mismatch')
        if fmt == 'csv':
            invoke('load', directory, '--on-existing', 'drop', '--no-local-infile')
            invoke('verify', directory)
            # Corruption must be rejected before an on-existing drop touches data.
            part = directory / manifest['parts'][0]['file']['path']
            original = part.read_bytes()
            part.write_bytes(b'corrupted release fixture')
            try:
                failure = invoke('load', directory, '--on-existing', 'drop', success=False)
                if failure.returncode == 0 or 'checksum mismatch' not in failure.stderr:
                    raise RuntimeError('migration accepted corrupt input: ' + failure.stderr)
                if sql(query).strip() != expected:
                    raise RuntimeError('migration corrupt-input check modified live data')
            finally:
                part.write_bytes(original)
        reports.append({'format': fmt, 'rows': 3, 'dump_load_verify': 'passed'})
    sql(f'DROP DATABASE {database}')
    return {'formats': reports, 'checks': ['typed-roundtrip', 'null', 'utf8', 'binary',
                                          'decimal', 'json', 'insert-fallback',
                                          'corrupt-input-rejected-before-ddl']}
