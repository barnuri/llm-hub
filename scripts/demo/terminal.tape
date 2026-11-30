# Terminal demo: Claude Code through llm-hub on Copilot Auto, with the status line and the model picker.
# Run it through scripts/demo/record-terminal.sh, which sets a clean HOME, cwd and prompt.
Output "/tmp/demo/out/terminal.gif"
Output "/tmp/demo/out/terminal.mp4"
Set Shell "bash"
Set FontSize 16
Set Width 1200
Set Height 700
Set Padding 16
Set Theme "Catppuccin Mocha"
Set TypingSpeed 60ms
Set Framerate 20

Hide
Type "export PS1='$ '; clear"
Enter
Show

Type "llm-hub claude copilot/auto"
Sleep 600ms
Enter
Sleep 8s
Enter
Sleep 4s

Type "Say hello in five words."
Sleep 500ms
Enter
Sleep 20s

Type "/model"
Sleep 800ms
Enter
Sleep 3s
Down
Sleep 800ms
Down
Sleep 800ms
Down
Sleep 2s
Escape
Sleep 1s

Sleep 1s
