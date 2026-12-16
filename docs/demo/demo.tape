# Regenerate docs/demo.gif with:
#   cargo build
#   PATH="$PWD/target/debug:$PATH" vhs docs/demo/demo.tape
Output docs/demo.gif

Set FontSize 15
Set Width 1280
Set Height 620
Set Padding 20
Set Shell bash
Set TypingSpeed 45ms

Hide
Type "bash docs/demo/setup.sh"
Enter
Sleep 800ms
Show

Type "DEMO=/tmp/ripcord-demo"
Enter
Sleep 400ms
Type "ripcord --config $DEMO/config.toml run --plan demo --quiet"
Enter
Sleep 1800ms
Type "echo 'hello from ripcord (edited)' > $DEMO/source/notes.txt && rm $DEMO/source/photos/img-002.jpg"
Enter
Sleep 700ms
Type "ripcord --config $DEMO/config.toml run --plan demo --quiet"
Enter
Sleep 1800ms
Type "ripcord --config $DEMO/config.toml snapshots --plan demo"
Enter
Sleep 1300ms
Type "ripcord --config $DEMO/config.toml verify --plan demo --deep --quiet"
Enter
Sleep 1500ms
Type "ripcord --config $DEMO/config.toml restore --plan demo --out $DEMO/restored --check --quiet"
Enter
Sleep 1700ms
Type "diff -r $DEMO/source $DEMO/restored/files && echo 'restore matches source byte for byte'"
Enter
Sleep 2500ms
