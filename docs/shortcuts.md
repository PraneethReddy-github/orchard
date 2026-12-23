# Shortcuts

Clipboard, files and notes travel between phone and computer with actions of Apple's Shortcuts app.
Nothing is installed on the phone, and no web page is involved. This needs a network. Over the
cable, use Photos and Files in Orchard instead.

The window shows the same steps with your own address, under Send & receive, Setup guide.
**These steps follow Apple's descriptions of the actions. They were not tried on an iPhone yet.**
Action names are the English ones of iOS 17 and later.

## Before

1. Send & receive, choose how phones reach the computer, Switch on.
   - *Through Tailscale* works everywhere between your own devices. Install Tailscale on both.
   - *With my own name and certificate* works in your network, or wherever that name leads.
2. An iPhone accepts only certificates that it trusts. Never switch that off. If there is no such
   way, use the cable.
3. Make the shortcut “Orchard” first. It holds the address and the key, and all others ask it.
4. Click Connect a phone, run “Pair with Orchard”, type the code and compare the name. The code counts
   once and only for a few minutes. Paste the key into “Orchard”.
5. Try “Send Clipboard to Linux” with a harmless word.

## Start them quickly

- Settings, Accessibility, Touch, Back Tap: double tap sends the clipboard, triple tap gets it.
- The Action Button, a widget on the Home Screen, or the Share Sheet.

## Take access back

Send & receive, the phone, Remove this phone. The key in the shortcut is worth nothing from then on. To
give a phone a new key, pair it again and choose its name under “This is”. The old key ends then. Delete the shortcuts if you give the phone away.

## Orchard

1. Dictionary: add a Text “address” with the value https://YOUR-COMPUTER:PORT and an empty Text “access”
2. Stop and Output: Dictionary

## Pair with Orchard

1. Run Shortcut: Orchard
2. Set Variable: name it Orchard, value Shortcut Result
3. Get Device Details: Device Name
4. Ask for Input: Text, with the question “Code on the computer”
5. Get Contents of URL: Orchard ▸ address, followed by /v1/pair. Method: POST. Request Body: JSON with a Text “code” = Provided Input and a Text “name” = Device Name
6. Set Variable: name it Answer, value Contents of URL
7. If: Answer ▸ message has any value
   1. Show Alert: Answer ▸ message
   2. Stop This Shortcut

   Otherwise:

   1. Text: Bearer, a space, then Answer ▸ token
   2. Copy to Clipboard: Text
   3. Show Alert: Paste this as “access” into the shortcut Orchard

## Send Clipboard to Linux

1. Run Shortcut: Orchard
2. Set Variable: name it Orchard, value Shortcut Result
3. Get Clipboard
4. Get Type: Clipboard
5. If: Type is Image
   1. Convert Image: Clipboard to JPEG
   2. Get Contents of URL: Orchard ▸ address, followed by /v1/clipboard. Method: POST. Headers: Authorization = Orchard ▸ access, Content-Type = image/jpeg. Request Body: File, Converted Image

   Otherwise:

   1. Get Contents of URL: Orchard ▸ address, followed by /v1/clipboard. Method: POST. Headers: Authorization = Orchard ▸ access. Request Body: JSON with a Text “text” = Clipboard
6. Set Variable: name it Answer, value If Result
7. If: Answer ▸ message has any value
   1. Show Alert: Answer ▸ message
   2. Stop This Shortcut

   Otherwise:

   1. Show Notification: Sent to the computer

## Get Clipboard from Linux

1. Run Shortcut: Orchard
2. Set Variable: name it Orchard, value Shortcut Result
3. Get Contents of URL: Orchard ▸ address, followed by /v1/clipboard?as=json. Headers: Authorization = Orchard ▸ access
4. Set Variable: name it Answer, value Contents of URL
5. If: Answer ▸ message has any value
   1. Show Alert: Answer ▸ message
   2. Stop This Shortcut

   Otherwise:

   1. If: Answer ▸ text has any value
      1. Copy to Clipboard: Answer ▸ text

      Otherwise:

      1. Base64 Encode: Decode, Answer ▸ image
      2. Copy to Clipboard: Base64 Decoded
   2. Show Notification: Copied from the computer

## Send to Orchard

1. Shortcut details: turn on Show in Share Sheet, and receive Images, Media, PDFs and Files
2. Run Shortcut: Orchard
3. Set Variable: name it Orchard, value Shortcut Result
4. Repeat with Each: Shortcut Input
   1. Get Details of Files: Name of Repeat Item
   2. Get Details of Files: File Extension of Repeat Item
   3. Text: Name, a dot, File Extension
5. Combine Text: Repeat Results with New Lines
6. Get Contents of URL: Orchard ▸ address, followed by /v1/offers. Method: POST. Headers: Authorization = Orchard ▸ access. Request Body: JSON with a Text “names” = Combined Text
7. Set Variable: name it Answer, value Contents of URL
8. If: Answer ▸ message has any value
   1. Show Alert: Answer ▸ message
   2. Stop This Shortcut

   Otherwise:

   1. Set Variable: name it Offer, value Answer ▸ offer
9. Repeat: 30 times
   1. If: Answer ▸ state is waiting
      1. Wait: 2 seconds
      2. Get Contents of URL: Orchard ▸ address, followed by /v1/offers/ and Offer. Headers: Authorization = Orchard ▸ access
      3. Set Variable: name it Answer, value Contents of URL
10. If: Answer ▸ state is not accepted
   1. Show Alert: The computer did not take the files
   2. Stop This Shortcut
11. Repeat with Each: Shortcut Input
   1. Get Contents of URL: Orchard ▸ address, followed by /v1/offers/, Offer, /files/ and Repeat Index. Method: PUT. Headers: Authorization = Orchard ▸ access. Request Body: File, Repeat Item
   2. Set Variable: name it Answer, value Contents of URL
   3. If: Answer ▸ message has any value
      1. Show Alert: Answer ▸ message
      2. Stop This Shortcut

      Otherwise:

12. Show Notification: The files are on the computer

## Get Files from Linux

1. Run Shortcut: Orchard
2. Set Variable: name it Orchard, value Shortcut Result
3. Get Contents of URL: Orchard ▸ address, followed by /v1/outbox. Headers: Authorization = Orchard ▸ access
4. Set Variable: name it Answer, value Contents of URL
5. If: Answer ▸ message has any value
   1. Show Alert: Answer ▸ message
   2. Stop This Shortcut

   Otherwise:

6. Repeat with Each: Answer ▸ items
   1. Set Variable: name it Item, value Repeat Item
   2. Get Contents of URL: Orchard ▸ address, followed by /v1/outbox/, Item ▸ item and ?as=file. Headers: Authorization = Orchard ▸ access
   3. Save File: Contents of URL, with Ask Where to Save
   4. Get Contents of URL: Orchard ▸ address, followed by /v1/outbox/, Item ▸ item and /saved. Method: POST. Headers: Authorization = Orchard ▸ access
7. Show Notification: Nothing more is waiting

## Share to Linux

1. Shortcut details: turn on Show in Share Sheet, and receive URLs, Safari web pages and Text. If there is no input: Ask For Text
2. Run Shortcut: Orchard
3. Set Variable: name it Orchard, value Shortcut Result
4. Get Type: Shortcut Input
5. If: Type is URL or Type is Safari web page
   1. Get URLs from Input: Shortcut Input
   2. Get Item from List: First Item from URLs
   3. Get Contents of URL: Orchard ▸ address, followed by /v1/notes. Method: POST. Headers: Authorization = Orchard ▸ access. Request Body: JSON with a Text “url” = Item from List

   Otherwise:

   1. Choose from Menu: with the choices Note and Task
   2. Under Note: Number: 0
   3. Under Task: Number: 1
   4. After the menu: Get Contents of URL: Orchard ▸ address, followed by /v1/notes. Method: POST. Headers: Authorization = Orchard ▸ access. Request Body: JSON with a Text “text” = Shortcut Input and a Boolean “task” = Menu Result
6. Set Variable: name it Answer, value If Result
7. If: Answer ▸ message has any value
   1. Show Alert: Answer ▸ message
   2. Stop This Shortcut

   Otherwise:

   1. Show Notification: The computer has it

## Get Notes from Linux

1. Run Shortcut: Orchard
2. Set Variable: name it Orchard, value Shortcut Result
3. Get Contents of URL: Orchard ▸ address, followed by /v1/notes. Headers: Authorization = Orchard ▸ access
4. Set Variable: name it Answer, value Contents of URL
5. If: Answer ▸ message has any value
   1. Show Alert: Answer ▸ message
   2. Stop This Shortcut

   Otherwise:

6. Repeat with Each: Answer ▸ items
   1. Set Variable: name it Item, value Repeat Item
   2. If: Item ▸ kind is task
      1. Add New Reminder: Item ▸ text
   3. If: Item ▸ kind is text
      1. Create Note: Item ▸ text
   4. If: Item ▸ kind is link
      1. Choose from Menu: Item ▸ text as the prompt, with the choices Open and Not now
      2. Under Open: Open URLs: Item ▸ text
   5. Get Contents of URL: Orchard ▸ address, followed by /v1/notes/, Item ▸ id and /done. Method: POST. Headers: Authorization = Orchard ▸ access
7. Show Notification: Nothing more is waiting

## Control Linux

1. Run Shortcut: Orchard
2. Set Variable: name it Orchard, value Shortcut Result
3. List: play, pause, next track, previous track, louder, quieter, mute, next slide, previous slide, picture of the screen. Keep only what you need, written exactly like this
4. Choose from List: List
5. Set Variable: name it Wanted, value Chosen Item
6. Get Contents of URL: Orchard ▸ address, followed by /v1/control. Headers: Authorization = Orchard ▸ access
7. Set Variable: name it Answer, value Contents of URL
8. If: Answer ▸ message has any value
   1. Show Alert: Answer ▸ message
   2. Stop This Shortcut

   Otherwise:

9. Get Contents of URL: Orchard ▸ address, followed by /v1/control. Method: POST. Headers: Authorization = Orchard ▸ access. Request Body: JSON with a Text “action” = Wanted and a Text “ticket” = Answer ▸ ticket
10. Set Variable: name it Answer, value Contents of URL
11. If: Answer ▸ message has any value
   1. Show Alert: Answer ▸ message
   2. Stop This Shortcut

   Otherwise:

   1. Show Notification: Answer ▸ result

## Linux Status

1. Run Shortcut: Orchard
2. Set Variable: name it Orchard, value Shortcut Result
3. Get Contents of URL: Orchard ▸ address, followed by /v1/status. Headers: Authorization = Orchard ▸ access
4. Set Variable: name it Answer, value Contents of URL
5. If: Answer ▸ message has any value
   1. Show Alert: Answer ▸ message
   2. Stop This Shortcut

   Otherwise:

   1. Show Result: Answer ▸ text
