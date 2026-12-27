"""Run packed consumer tests in four processes, each with its own feed and compiler cache."""
import json
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor

PROJECT = 'tests/Atli.Reports.Tailwind.Tests/Atli.Reports.Tailwind.Tests.csproj'
OUTPUT = 'artifacts/tailwind-tests'
GROUPS = 4


def main():
    args = sys.argv[1:]
    if '--no-build' in args:
        args.remove('--no-build')
    else:
        subprocess.run(['dotnet', 'build', PROJECT, '--output', OUTPUT, '-p:UseAppHost=false'], check=True)
    # Run the portable module directly so discovery and each group skip MSBuild.
    command = ['dotnet', 'test', '--root-directory', OUTPUT, '--test-modules', 'Atli.Reports.Tailwind.Tests.dll']
    # Apply the platform's browser filter during discovery. Include new tests automatically.
    discovery = subprocess.check_output([*command, '--list-tests', 'json', *args])
    container, = json.loads(discovery)['testContainers']
    tests = [test['uid'] for test in container['tests']]
    if not tests or len(set(tests)) != len(tests):
        raise SystemExit('Expected a nonempty list of unique Tailwind test IDs')

    def run(group):
        ids = tests[group::GROUPS]
        subprocess.run([*command, '--results-directory', f'artifacts/tailwind/group-{group}',
                        '--minimum-expected-tests', str(len(ids)), '--filter-uid', *ids], check=True)

    with ThreadPoolExecutor(max_workers=GROUPS) as pool:
        list(pool.map(run, range(min(GROUPS, len(tests)))))


if __name__ == '__main__':
    main()
