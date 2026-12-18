#!/usr/bin/env bash
# Run from the workspace root in nix develop with the reference's Python interpreter.
set -euo pipefail
reference=$(realpath "${1:?Pass the path to the Microsoft FreeHand checkout}")
binary=$(realpath "${2:-target/debug/freehand}")
python=$(command -v "${PYTHON:-python3}")
test -x "$binary"
test -f "$reference/src/freehand/cli.py"
"$python" -B -c 'import rich, prompt_toolkit'
mkdir -p target/migration
repo=$(mktemp -d "$PWD/target/migration/compare.XXXXXXXX")
echo "Offline recordings and comparison report in $repo"
rust-anything analyze "$reference" --whole-app -o "$repo/analysis.md"
rust-anything rules "$reference"

# Give each invocation a new HOME and only PATH. The reference receives no host credentials.
for runner in reference native; do
    {
        echo '#!/usr/bin/env bash'
        echo 'set -eu'
        echo 'home=$(mktemp -d)'
        echo "trap 'rm -rf \"\$home\"' EXIT"
        printf '%s ' 'env -i PATH="$PATH" HOME="$home" FREEHAND_HOME="$home/.freehand"'
        if [[ "$runner" == reference ]]; then
            printf 'PYTHONPATH=%q %q -B -m freehand ' "$reference/src" "$python"
        else
            printf '%q ' "$binary"
        fi
        echo '"$@"'
    } >"$repo/$runner"
    chmod +x "$repo/$runner"
done

# No discovered README examples or generated inputs. They could initiate interactive sign-in.
rust-anything app record "$repo" --name freehand --inputs "$PWD/rust/cli-inputs.jsonl" --no-traps -- ./reference
rust-anything app replay "$repo"
rust-anything app replay "$repo" --build ./native
