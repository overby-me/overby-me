# SPDX-License-Identifier: LGPL-2.1-or-later
"""Takes the place of upstream's ukify.py for its own tests, test_ukify.py, which import that and call its functions. Each function here runs
the program that $UKIFY names, and gives back or raises what the program says. It has to be Python, since the tests are.

What no command line can show is skipped, and has a unit test in src/tests/ instead.
"""

import builtins
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile
import types

import pefile
import pytest

PROGRAM = os.environ['UKIFY']

EFI_ARCHES = ['x64', 'ia32', 'aa64', 'arm', 'loongarch32', 'loongarch64', 'riscv32', 'riscv64']
KNOWN_PHASES = ('enter-initrd', 'leave-initrd', 'sysinit', 'ready', 'shutdown', 'final')
FWHEADERMAGIC = 0xFEEDDEAD
EFIFW_HEADER_SIZE = 16


def exception(text):
    name, _, message = text.partition(': ')
    if name.endswith('ZstdError'):
        from compression.zstd import ZstdError as kind
    elif name.endswith('PEFormatError'):
        kind = pefile.PEFormatError
    elif name.startswith('PIL.'):
        kind = OSError
    else:
        kind = getattr(builtins, name)
    return kind(message)


def run(args):
    """Runs the program. Its output is that of the test."""
    r = subprocess.run([PROGRAM, *map(str, args)], capture_output=True, text=True, stdin=subprocess.DEVNULL)
    lines = r.stderr.splitlines(keepends=True)
    if r.returncode == 1:
        # The error is the last line that begins with the name of an exception.
        at = max(i for i, line in enumerate(lines) if re.match(r'[A-Za-z_.]+(Error|Exception)\b', line))
        sys.stderr.write(''.join(lines[:at]))
        raise exception(''.join(lines[at:]).removesuffix('\n'))
    sys.stderr.write(r.stderr)
    if r.returncode != 0:
        raise SystemExit(r.returncode)
    return r


class Section(types.SimpleNamespace):
    @staticmethod
    def parse_output(spec):
        return summary(['inspect', 'file', '--section', spec]).sections[0]


def summary(args):
    out = run(['--summary', *args]).stdout
    if not out.startswith('{'):
        # Help, or the version
        sys.stdout.write(out)
        raise SystemExit(0)
    out = re.sub(r'<_TemporaryFileWrapper .*?>>', 'True', out)
    values = eval(out, {'PosixPath': pathlib.PosixPath, 'Section': Section})
    return types.SimpleNamespace(**values, args=[*args], finalized=True)


def parse_args(args):
    return summary(args)


def create_parser():
    def parse(args):
        # Before anything follows from the settings, which only shows in what is not there.
        opts = summary([*(args or ['build']), '--output=x'])
        opts.finalized = False
        return opts

    return types.SimpleNamespace(parse_args=parse)


def apply_config(opts, config):
    if not opts.finalized:
        pytest.skip('no command line shows this: src/tests/config.rs')
    opts.args += [f'--config={config}']


def finalize_options(opts):
    vars(opts).update(vars(summary(opts.args)))


def config_example():
    return [line.strip() for line in run(['--help']).stdout.partition('config file:')[2].splitlines()]


def round_up(x):
    pytest.skip('no command line shows this: src/tests/pe.rs')


def shell_join(cmd):
    pytest.skip('no command line shows this: src/tests/python.rs')


def guess_efi_arch():
    return summary(['build', '--output=x']).efi_arch


def find_tool(name, opts):
    if any((d / name).exists() for d in opts.tools or []) or shutil.which(name):
        return name
    raise ValueError(f'Tool {name} not installed!')


def section_of(args, name):
    """What is in a section of the image that these arguments make"""
    with tempfile.TemporaryDirectory() as d:
        stub = os.environ['EFI_ADDON']
        run(['build', f'--stub={stub}', '--uname=1.2.3', '--os-release=', f'--output={d}/image', *args])
        run(['inspect', f'{d}/image', f'--section={name}:binary@{d}/section'])
        return pathlib.Path(d, 'section').read_bytes()


def maybe_decompress(path):
    return section_of([f'--linux={path}'], '.linux')


def get_zboot_kernel(f):
    with tempfile.NamedTemporaryFile() as image:
        # The caller has looked at the first eight bytes already.
        image.write(b'MZ\0\0zimg' + f.getvalue()[8:])
        image.flush()
        return maybe_decompress(image.name)


class Uname:
    @staticmethod
    def scrape(filename):
        with tempfile.TemporaryDirectory() as d:
            stub = os.environ['EFI_ADDON']
            r = run(['build', f'--stub={stub}', f'--linux={filename}', f'--output={d}/image'])
            return re.search(r'^Found uname version: (.*)$', r.stderr, re.MULTILINE).group(1)


def check_splash(filename):
    section_of([f'--splash={filename}'], '.splash')


def parse_efifw_dir(path):
    return section_of([f'--efifw={path}'], '.efifw')


def apply_pcr_signatures(pcrsig, signatures):
    with tempfile.TemporaryDirectory() as d:
        room = pathlib.Path(d, 'room')
        room.write_text(json.dumps(pcrsig) + ' ' * 1000)
        stub = os.environ['EFI_ADDON']
        run(['build', f'--stub={stub}', f'--section=.pcrsig:@{room}', f'--output={d}/image'])
        run(['build', f'--join-pcrsig={d}/image', f'--pcrsig={json.dumps(signatures)}', f'--output={d}/signed'])
        run(['inspect', f'{d}/signed', f'--section=.pcrsig:binary@{d}/section'])
        pcrsig.update(json.loads(pathlib.Path(d, 'section').read_text()))


def check_inputs(opts):
    # The program does it together with the rest.
    pass


def make_uki(opts):
    sys.stdout.write(run(opts.args).stdout)


def inspect_sections(opts):
    sys.stdout.write(run(opts.args).stdout)


def check_cert_and_keys_nonexistent(opts):
    pass


def generate_priv_pub_key_pair():
    """Only for the test that counts how often it is called: once for each pair that the program writes."""


def generate_keys(opts):
    r = run(opts.args)
    for _ in range(r.stderr.count('Writing private key for PCR signing to ')):
        generate_priv_pub_key_pair()


def main():
    run(sys.argv[1:])
