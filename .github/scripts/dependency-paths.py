#!/usr/bin/env python3
"""Select expensive dependency checks from changed paths; docs-only PRs still finish the gate."""
import subprocess
import sys


# These workflows maintain dependencies but are not inputs to the application build.
# Changes to their scripts, shared CI logic or unknown files still take the normal path.
MAINTENANCE = {
    '.github/dependabot.yml',
    '.github/workflows/chrome-headless-shell-bump.yml',
    '.github/workflows/dependency-updates.yml',
    '.github/workflows/pr-cache-cleanup.yml',
}


def select(paths, *, main=False):
    if not main:
        paths = [p for p in paths if p not in MAINTENANCE and p != 'README.md'
                 and not (p.startswith('docs/') and p.endswith('.md'))]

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
    return {'application': main or bool(paths),
            'server': server,
            'tailwind': main or tailwind,
            # The example AppHost runs the server too.
            'aspire': runtime or server,
            'runtime': runtime,
            'devcontainer': any(p.startswith('.devcontainer/') for p in paths),
            'benchmark': 'benchmarks/load/compose.yaml' in paths}


if __name__ == '__main__':
    paths = subprocess.check_output(['git', 'diff', '--name-only', '--no-renames', '-z', sys.argv[1], 'HEAD']).decode().split('\0')
    for key, value in select(list(filter(None, paths)), main='--main' in sys.argv[2:]).items():
        print(f'{key}={str(value).lower()}')
