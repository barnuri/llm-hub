# Terminal demo: Claude Code through llm-hub on Copilot Auto, status line before and after a reply.
# Run it through scripts/demo/record-status-line.sh, which sets a clean HOME, cwd and prompt.
Output "/tmp/demo/out/status-line.gif"
Output "/tmp/demo/out/status-line.mp4"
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
Sleep 3s

Type "Say hello in five words."
Sleep 500ms
Enter
Sleep 20s
Sleep 4s
