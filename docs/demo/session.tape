# The first demo in the README: store three documents, then filter, sort and
# group them.
#
# Needs segmentum on PATH. From the repository root: sh docs/demo/record.sh

Output docs/demo/session.gif

Set Shell bash
Set FontSize 15
Set Width 1180
Set Height 640
Set Padding 24
Set Framerate 24
Set Theme "GitHub Dark"
Set TypingSpeed 35ms
Set WaitPattern /^>>$/

Hide
Type `export PS1='$ ' && cd "$(mktemp -d /tmp/shopXXX)" && clear`
Enter
Wait /^\$$/
Show

Sleep 600ms
Type "segmentum --file shop.sdb"
Sleep 400ms
Enter
Wait
Sleep 600ms

Type `insert {"_id": "user/alice", "name": "Alice", "age": 31, "city": "Baku"}`
Enter
Wait
Type `insert {"_id": "user/bob", "name": "Bob", "age": 25, "city": "Ganja"}`
Enter
Wait
Type `insert {"_id": "user/carol", "name": "Carol", "age": 42, "city": "Baku"}`
Enter
Wait
Sleep 800ms

Type `select where city = "Baku" order by age desc`
Sleep 400ms
Enter
Wait
Sleep 2.5s

Type "group by city"
Sleep 400ms
Enter
Wait
Sleep 5s
