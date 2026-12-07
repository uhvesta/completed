"""Minimal self-contained sh_test rule compatible with Bazel 7/8/9 without external deps."""

def _sh_test_impl(ctx):
    if len(ctx.files.srcs) != 1:
        fail("sh_test expects exactly one file in srcs")
    src = ctx.files.srcs[0]
    exe = ctx.actions.declare_file(ctx.label.name + ".sh")
    ctx.actions.symlink(
        output = exe,
        target_file = src,
        is_executable = True,
    )
    runfiles = ctx.runfiles(files = ctx.files.data + [src])
    return [
        DefaultInfo(
            executable = exe,
            runfiles = runfiles,
        ),
    ]

sh_test = rule(
    implementation = _sh_test_impl,
    attrs = {
        "srcs": attr.label_list(allow_files = True, mandatory = True),
        "data": attr.label_list(allow_files = True),
    },
    test = True,
)
