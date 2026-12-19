cargo_build = custom_target(
    'cargo-build',
    build_by_default : true,
    build_always_stale : true,
    output : 'coruja-magpie',
    console : true,
    install : true,
    install_dir : get_option('bindir'),
    command : [
        'sh', '-c', 'env '
        + ' env '.join(cargo_env)
        + ' ' + cargo_bin.full_path() + ' build ' + ' '.join(cargo_opt)
        + ' ' + '&&'
        + ' ' + 'cp ' + meson.project_build_root() + '/src' + '/' + build_opt + '/magpie' + ' ' + '@OUTPUT@'
    ]
)

test(
    'cargo-test',
    find_program('sh'),
    args : [
        '-c', 'env '
        + ' env '.join(cargo_env)
        + ' ' + cargo_bin.full_path() + ' test --workspace --all-features ' + ' '.join(cargo_opt)
    ],
    suite : 'rust',
    timeout : 0,
    is_parallel : false,
    verbose : true,
)
