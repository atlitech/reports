#!/usr/bin/env python3
"""Select expensive dependency checks from changed paths; docs-only PRs still finish the gate."""
import subprocess
import sys


def select(paths):
    server = any(p.startswith(('rust/', 'deploy/', 'benchmarks/fixtures/', 'src/Atli.Reports.Client/', '.github/')) and
                 not (p.startswith('rust/') and p.endswith('.md')) or
                 p in ('scripts/create-reports-api-key.sh', '.devcontainer/tools/chrome-headless-shell-install.sh')
                 for p in paths)
    runtime = any(p.startswith(('src/', 'examples/', '.github/', 'deploy/', 'scripts/')) or p in
                  ('Directory.Build.props', 'Directory.Packages.props', 'global.json', 'Atli.Reports.slnx')
                  or p.startswith('tests/Atli.Reports.AppHost.Tests/') for p in paths)
    tailwind = any(p.startswith(('src/', 'tests/', 'examples/', 'assets/', '.github/', '.config/')) or
                   p.endswith(('.cs', '.csproj', '.props', '.targets', '.slnx', '.razor')) or
                   p.lower() in ('global.json', 'nuget.config', '.editorconfig') for p in paths)
    return {'server': server,
            'tailwind': tailwind,
            # The example AppHost runs the server too.
            'aspire': runtime or server,
            'runtime': runtime,
            'devcontainer': any(p.startswith('.devcontainer/') for p in paths),
            'benchmark': 'benchmarks/load/compose.yaml' in paths}


if __name__ == '__main__':
    paths = subprocess.check_output(['git', 'diff', '--name-only', '--no-renames', '-z', sys.argv[1], 'HEAD']).decode().split('\0')
    for key, value in select(paths).items():
        print(f'{key}={str(value).lower()}')
