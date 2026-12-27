# The crash demo in the README: the end of the file is cut off, as a power
# failure in the middle of a write leaves it, and the database is opened again.
#
# Needs segmentum on PATH. From the repository root: sh docs/demo/record.sh

Output docs/demo/crash.gif

Set Shell bash
Set FontSize 15
Set Width 1180
Set Height 560
Set Padding 24
Set Framerate 24
Set Theme "GitHub Dark"
Set TypingSpeed 35ms
Set WaitPattern /^\$$/

Hide
Type `export PS1='$ ' && cd "$(mktemp -d /tmp/shopXXX)" && for n in 1 2 3; do echo "insert {\"_id\": \"order/$n\", \"total\": ${n}0}"; done | segmentum --file shop.sdb --script - > /dev/null; clear`
Enter
Wait
Show

Sleep 600ms
Type `echo "count" | segmentum --file shop.sdb --script -`
Sleep 400ms
Enter
Wait
Sleep 1.5s

Type "truncate -s -10 shop.sdb   # the power fails while order/3 is being written"
Sleep 800ms
Enter
Wait
Sleep 1s

Type `echo "select" | segmentum --file shop.sdb --script -`
Sleep 400ms
Enter
Wait
Sleep 4s

Type "segmentum --file shop.sdb --verify"
Sleep 400ms
Enter
Wait
Sleep 5s
