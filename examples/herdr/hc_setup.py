"""Build both Core peers and the upstream loopback relay in disposable storage."""
import os
from pathlib import Path
import subprocess as sp

import toolchain

REVISION = '87897769d249586853732804463d7932d8b5fcde'
TARGET = 'x86_64-unknown-linux-musl'
BRIDGE = """
#[test]
#[ignore]
fn isolated_bridge() {
    let rt = TestRuntime::new();
    let relay = SelfHostedRelay::start(&rt.handle());
    let home = std::path::PathBuf::from(std::env::var_os("LAB_HOME").unwrap());
    let data = serde_json::json!([relay.url, relay.ca_sha256, relay.claim_token]);
    std::fs::write(home.join("boot.tmp"), data.to_string()).unwrap();
    std::fs::rename(home.join("boot.tmp"), home.join("boot.json")).unwrap();
    for _ in 0..9000 {
        if home.join("stop").exists() { break; }
        std::thread::sleep(Duration::from_millis(100));
    }
}
"""


def prepare(directory: Path, env: dict):
    source = directory / 'core'
    source.mkdir()
    build = toolchain.setup(directory, env)

    def run(*args):
        sp.run(args, cwd=source, env=build, check=True)

    run('git', 'init', '-q')
    run('git', 'fetch', '-q', '--depth=1', 'https://github.com/herdrdev/herdr-core.git', REVISION)
    run('git', 'checkout', '-q', '--detach', REVISION)
    run('git', 'submodule', 'update', '--init', '--depth', '1', '--quiet')
    with (source / 'crates/herdr-core/tests/network/main.rs').open('a') as f:
        f.write(BRIDGE)
    sysroot = sp.check_output(['rustc', '--print', 'sysroot'], env=build, text=True).strip()
    lib = Path(sysroot) / 'lib'
    (lib / 'rustlib/aarch64-apple-darwin/lib/libLLVM.dylib').symlink_to(lib / 'libLLVM.dylib')
    ar = directory / 'zig-ar'
    ar.write_text('#!/bin/sh\nexec zig ar "$@"\n')
    ar.chmod(0o700)
    build.update(PATH=sysroot + '/lib/rustlib/aarch64-apple-darwin/bin:' + build['PATH'],
                 CC_x86_64_unknown_linux_musl=str(source / 'scripts/zig-cc-cross.sh'),
                 AR_x86_64_unknown_linux_musl=str(ar),
                 CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER='rust-lld',
                 CARGO_PROFILE_DEV_DEBUG='0', CARGO_BUILD_JOBS='5', CARGO_INCREMENTAL='0',
                 CFLAGS_x86_64_unknown_linux_musl='-O2 -fno-sanitize=undefined')
    print('Building Herdr Core for Mac and Linux. This can take several minutes.', flush=True)
    run('cargo', 'test', '-q', '--locked', '-p', 'herdr-core', '--test', 'network', '--no-run')
    run('cargo', 'build', '-q', '--locked', '--bin', 'herdr-core', '--target', TARGET)
    target = source / 'target'
    relay, = (p for p in (target / 'debug/build/herdr-core').glob('*/out/network-*') if os.access(p, os.X_OK))
    return target / 'debug/herdr-core', target / TARGET / 'debug/herdr-core', relay
