# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This source code is dual-licensed under either the MIT license found in the
# LICENSE-MIT file in the root directory of this source tree or the Apache
# License, Version 2.0 found in the LICENSE-APACHE file in the root directory
# of this source tree. You may select, at your option, one of the
# above-listed licenses.

_COPY = """
        test "${BUCK_SCRATCH_PATH+x}" = ""
        test "$1" = inputs/first
        test "$SECOND" = inputs/second
        test "$2" = outputs/result.txt
        test ! -e BUCK
        cat "$1" "$SECOND" > "$2"
    """

def _copy(ctx):
    out = ctx.actions.declare_output("result.txt", has_content_based_path = False)
    output = out.as_output()
    case = ctx.attrs.case
    script = _COPY
    first_path = "inputs/first"
    second_path = "inputs/second"
    output_path = "outputs/result.txt"
    if case == "absolute":
        first_path = "/inputs/first"
    elif case == "escape":
        first_path = "../first"
    elif case == "duplicate":
        second_path = first_path
    elif case == "ancestor":
        output_path = "inputs/first/child"
    elif case == "wrong_mapping":
        first_path = "inputs/wrong"
    elif case == "missing_output":
        script = 'cat "$1" "$SECOND" > "$2.not-declared"'
    elif case == "parallel":
        script = 'set -C; sleep 1; cat "$1" "$SECOND" > "$2"'

    second = ctx.attrs.second
    if case in ("path_only", "path_and_contents"):
        second = ctx.actions.declare_output("generated.txt", has_content_based_path = True)
        ctx.actions.write(second, "second\n")

    paths = [(ctx.attrs.first, first_path), (output, output_path)]
    if case != "unmapped":
        paths.append((second, second_path))
    if case == "duplicate_artifact":
        paths.append((ctx.attrs.first, "inputs/another"))
    env = {"SECOND": cmd_args(second)}
    if case == "injected_scratch":
        env["BUCK_SCRATCH_PATH"] = "scratch"
    args = ["/bin/sh", "-ec", script, "copy", ctx.attrs.first, output]
    if case in ("path_only", "path_and_contents"):
        env["SECOND"] = cmd_args(second, ignore_artifacts = True)
        if case == "path_and_contents":
            args = cmd_args(args, hidden = second)

    ctx.actions.run(
        args,
        category = "copy_inputs",
        env = env,
        artifact_paths = paths,
        working_directory = "work",
        scratch = False,
    )
    return [DefaultInfo(default_output = out)]

def _normal(ctx):
    out = ctx.actions.declare_output("result.txt", has_content_based_path = False)
    ctx.actions.run(
        ["/bin/sh", "-ec", 'test -d "$BUCK_SCRATCH_PATH"; cat "$2" "$3" > "$1"', "copy", out.as_output(), ctx.attrs.first, ctx.attrs.second],
        category = "copy_inputs",
        **({"scratch": False} if ctx.attrs.disable_scratch else {}),
    )
    return [DefaultInfo(default_output = out)]

copy = rule(
    impl = _copy,
    attrs = {
        "case": attrs.string(default = ""),
        "first": attrs.source(),
        "second": attrs.source(),
    },
)
normal = rule(
    impl = _normal,
    attrs = {
        "disable_scratch": attrs.bool(default = read_config("fixture", "disable_scratch", "false") == "true"),
        "first": attrs.source(),
        "second": attrs.source(),
    },
)

def _check_mapped_root(ctx):
    out = ctx.actions.declare_output("result.txt", has_content_based_path = False)
    output = out.as_output()
    script = """
        if test -e TARGETS.fixture; then
            echo 'fixture build file is visible' >&2
            exit 17
        fi
        printf 'private root\\n' > "$1"
    """
    ctx.actions.run(
        ["/bin/sh", "-ec", script, "check_root", output],
        category = "check_mapped_root",
        **({"artifact_paths": [(output, "result.txt")]} if ctx.attrs.mapped else {}),
    )
    return [DefaultInfo(default_output = out)]

check_mapped_root = rule(
    impl = _check_mapped_root,
    attrs = {"mapped": attrs.bool()},
)

def _argv0(ctx):
    shell = ctx.actions.declare_output("shell", has_content_based_path = False)
    ctx.actions.run(["/bin/cp", "-p", "/bin/bash", shell.as_output()], category = "copy_shell", local_only = True)
    out = ctx.actions.declare_output("argv0.txt", has_content_based_path = False)
    ctx.actions.run(
        [
            cmd_args(shell, format = "./{}"),
            "-c",
            'printf "%s\\n" "$0" > "$OUT"',
        ],
        env = {"OUT": cmd_args(out.as_output())},
        artifact_paths = [(shell, "bin/shell"), (out.as_output(), "argv0.txt")],
        category = "capture_argv0",
        local_only = True,
    )
    return [DefaultInfo(default_output = out)]

argv0 = rule(impl = _argv0, attrs = {})

InputSet = transitive_set(args_projections = {"command": lambda value: value})

def _copy_tset(ctx):
    inner = ctx.actions.tset(
        InputSet,
        value = cmd_args(hidden = ctx.attrs.second, experimental_salt_hidden = ctx.attrs.salted),
    )
    transitive = ctx.actions.tset(InputSet, children = [inner]).project_as_args("command")
    out = ctx.actions.declare_output("result.txt")
    ctx.actions.run(
        cmd_args(
            ["/bin/sh", "-ec", 'cat "$1" inputs/second > "$2"', "copy", ctx.attrs.first, out.as_output()],
            hidden = transitive,
        ),
        artifact_paths = [(ctx.attrs.first, "inputs/first"), (ctx.attrs.second, "inputs/second"), (out.as_output(), "result.txt")],
        category = "copy_tset",
        working_directory = "work",
    )
    return [DefaultInfo(default_output = out)]

copy_tset = rule(
    impl = _copy_tset,
    attrs = {
        "first": attrs.source(),
        "salted": attrs.bool(),
        "second": attrs.source(),
    },
)

def _pair(ctx):
    file = ctx.actions.declare_output("a.txt", has_content_based_path = False)
    directory = ctx.actions.declare_output("z-dir", dir = True, has_content_based_path = False)
    script = 'cat "$1" > "$2"; mkdir "$3"; cat "$4" > "$3/data.txt"'
    mapped_directory = "outputs/a"
    if ctx.attrs.missing_directory:
        mapped_directory = "outputs/unwritten"
        script = 'cat "$1" > "$2"; mkdir outputs/a; cat "$4" > outputs/a/data.txt'
    ctx.actions.run(
        [
            "/bin/sh",
            "-ec",
            script,
            "pair",
            ctx.attrs.first,
            file.as_output(),
            directory.as_output(),
            ctx.attrs.second,
        ],
        artifact_paths = [
            (ctx.attrs.first, "inputs/first"),
            (ctx.attrs.second, "inputs/second"),
            (file.as_output(), "outputs/z"),
            (directory.as_output(), mapped_directory),
        ],
        category = "pair",
        working_directory = "work",
    )
    return [DefaultInfo(default_output = file, sub_targets = {"dir": [DefaultInfo(default_output = directory)]})]

pair = rule(
    impl = _pair,
    attrs = {
        "first": attrs.source(),
        "missing_directory": attrs.bool(default = False),
        "second": attrs.source(),
    },
)

def _projected(ctx):
    directory = ctx.actions.copied_dir("bundle", {"nested/data.txt": ctx.attrs.first})
    data = directory.project("nested/data.txt")
    out = ctx.actions.declare_output("result.txt")
    ctx.actions.run(
        cmd_args(
            ["/bin/sh", "-ec", 'test "$1" = ./info.txt; cat "inputs/$1" > "$2"', "copy", cmd_args(data, relative_to = (ctx.attrs.anchor, 1)), out.as_output()],
            hidden = ctx.attrs.anchor,
        ),
        artifact_paths = [(data, "inputs/info.txt"), (ctx.attrs.anchor, "inputs/anchor"), (out.as_output(), "result.txt")],
        category = "copy_projected",
        working_directory = "work",
    )
    return [DefaultInfo(default_output = out)]

projected = rule(impl = _projected, attrs = {"anchor": attrs.source(), "first": attrs.source()})
