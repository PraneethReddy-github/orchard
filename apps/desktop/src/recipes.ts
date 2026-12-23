/**
 * What to put together in the Shortcuts app, step by step. Action names are the English ones of
 * iOS 17 and later. Nothing here holds a code or a key, because those belong to one phone only.
 */
export type Step = string | { when: string; then: Step[]; otherwise?: Step[] }

export interface Recipe {
  id:
    | 'orchard'
    | 'pair'
    | 'send'
    | 'get'
    | 'files'
    | 'fetch'
    | 'share'
    | 'notes'
    | 'control'
    | 'status'
  name: string
  steps: Step[]
}

const start = ['Run Shortcut: Orchard', 'Set Variable: name it Orchard, value Shortcut Result']
const key = 'Headers: Authorization = Orchard ▸ access'
const orMessage = (then: Step[]): Step => ({
  when: 'If: Answer ▸ message has any value',
  then: ['Show Alert: Answer ▸ message', 'Stop This Shortcut'],
  otherwise: then,
})

export function recipes(address: string): Recipe[] {
  return [
    {
      id: 'orchard',
      name: 'Orchard',
      steps: [
        `Dictionary: add a Text “address” with the value ${address} and an empty Text “access”`,
        'Stop and Output: Dictionary',
      ],
    },
    {
      id: 'pair',
      name: 'Pair with Orchard',
      steps: [
        ...start,
        'Get Device Details: Device Name',
        'Ask for Input: Text, with the question “Code on the computer”',
        'Get Contents of URL: Orchard ▸ address, followed by /v1/pair. Method: POST. Request Body: JSON with a Text “code” = Provided Input and a Text “name” = Device Name',
        'Set Variable: name it Answer, value Contents of URL',
        orMessage([
          'Text: Bearer, a space, then Answer ▸ token',
          'Copy to Clipboard: Text',
          'Show Alert: Paste this as “access” into the shortcut Orchard',
        ]),
      ],
    },
    {
      id: 'send',
      name: 'Send Clipboard to Linux',
      steps: [
        ...start,
        'Get Clipboard',
        'Get Type: Clipboard',
        {
          when: 'If: Type is Image',
          then: [
            'Convert Image: Clipboard to JPEG',
            `Get Contents of URL: Orchard ▸ address, followed by /v1/clipboard. Method: POST. ${key}, Content-Type = image/jpeg. Request Body: File, Converted Image`,
          ],
          otherwise: [
            `Get Contents of URL: Orchard ▸ address, followed by /v1/clipboard. Method: POST. ${key}. Request Body: JSON with a Text “text” = Clipboard`,
          ],
        },
        'Set Variable: name it Answer, value If Result',
        orMessage(['Show Notification: Sent to the computer']),
      ],
    },
    {
      id: 'get',
      name: 'Get Clipboard from Linux',
      steps: [
        ...start,
        `Get Contents of URL: Orchard ▸ address, followed by /v1/clipboard?as=json. ${key}`,
        'Set Variable: name it Answer, value Contents of URL',
        orMessage([
          {
            when: 'If: Answer ▸ text has any value',
            then: ['Copy to Clipboard: Answer ▸ text'],
            otherwise: [
              'Base64 Encode: Decode, Answer ▸ image',
              'Copy to Clipboard: Base64 Decoded',
            ],
          },
          'Show Notification: Copied from the computer',
        ]),
      ],
    },
    {
      id: 'files',
      name: 'Send to Orchard',
      steps: [
        'Shortcut details: turn on Show in Share Sheet, and receive Images, Media, PDFs and Files',
        ...start,
        {
          when: 'Repeat with Each: Shortcut Input',
          then: [
            'Get Details of Files: Name of Repeat Item',
            'Get Details of Files: File Extension of Repeat Item',
            'Text: Name, a dot, File Extension',
          ],
        },
        'Combine Text: Repeat Results with New Lines',
        `Get Contents of URL: Orchard ▸ address, followed by /v1/offers. Method: POST. ${key}. Request Body: JSON with a Text “names” = Combined Text`,
        'Set Variable: name it Answer, value Contents of URL',
        orMessage(['Set Variable: name it Offer, value Answer ▸ offer']),
        {
          when: 'Repeat: 30 times',
          then: [
            {
              when: 'If: Answer ▸ state is waiting',
              then: [
                'Wait: 2 seconds',
                `Get Contents of URL: Orchard ▸ address, followed by /v1/offers/ and Offer. ${key}`,
                'Set Variable: name it Answer, value Contents of URL',
              ],
            },
          ],
        },
        {
          when: 'If: Answer ▸ state is not accepted',
          then: ['Show Alert: The computer did not take the files', 'Stop This Shortcut'],
        },
        {
          when: 'Repeat with Each: Shortcut Input',
          then: [
            `Get Contents of URL: Orchard ▸ address, followed by /v1/offers/, Offer, /files/ and Repeat Index. Method: PUT. ${key}. Request Body: File, Repeat Item`,
            'Set Variable: name it Answer, value Contents of URL',
            orMessage([]),
          ],
        },
        'Show Notification: The files are on the computer',
      ],
    },
    {
      id: 'fetch',
      name: 'Get Files from Linux',
      steps: [
        ...start,
        `Get Contents of URL: Orchard ▸ address, followed by /v1/outbox. ${key}`,
        'Set Variable: name it Answer, value Contents of URL',
        orMessage([]),
        {
          when: 'Repeat with Each: Answer ▸ items',
          then: [
            'Set Variable: name it Item, value Repeat Item',
            `Get Contents of URL: Orchard ▸ address, followed by /v1/outbox/, Item ▸ item and ?as=file. ${key}`,
            'Save File: Contents of URL, with Ask Where to Save',
            `Get Contents of URL: Orchard ▸ address, followed by /v1/outbox/, Item ▸ item and /saved. Method: POST. ${key}`,
          ],
        },
        'Show Notification: Nothing more is waiting',
      ],
    },
    {
      id: 'share',
      name: 'Share to Linux',
      steps: [
        'Shortcut details: turn on Show in Share Sheet, and receive URLs, Safari web pages and Text. If there is no input: Ask For Text',
        ...start,
        'Get Type: Shortcut Input',
        {
          when: 'If: Type is URL or Type is Safari web page',
          then: [
            'Get URLs from Input: Shortcut Input',
            'Get Item from List: First Item from URLs',
            `Get Contents of URL: Orchard ▸ address, followed by /v1/notes. Method: POST. ${key}. Request Body: JSON with a Text “url” = Item from List`,
          ],
          otherwise: [
            'Choose from Menu: with the choices Note and Task',
            'Under Note: Number: 0',
            'Under Task: Number: 1',
            `After the menu: Get Contents of URL: Orchard ▸ address, followed by /v1/notes. Method: POST. ${key}. Request Body: JSON with a Text “text” = Shortcut Input and a Boolean “task” = Menu Result`,
          ],
        },
        'Set Variable: name it Answer, value If Result',
        orMessage(['Show Notification: The computer has it']),
      ],
    },
    {
      id: 'notes',
      name: 'Get Notes from Linux',
      steps: [
        ...start,
        `Get Contents of URL: Orchard ▸ address, followed by /v1/notes. ${key}`,
        'Set Variable: name it Answer, value Contents of URL',
        orMessage([]),
        {
          when: 'Repeat with Each: Answer ▸ items',
          then: [
            'Set Variable: name it Item, value Repeat Item',
            { when: 'If: Item ▸ kind is task', then: ['Add New Reminder: Item ▸ text'] },
            { when: 'If: Item ▸ kind is text', then: ['Create Note: Item ▸ text'] },
            {
              when: 'If: Item ▸ kind is link',
              then: [
                'Choose from Menu: Item ▸ text as the prompt, with the choices Open and Not now',
                'Under Open: Open URLs: Item ▸ text',
              ],
            },
            `Get Contents of URL: Orchard ▸ address, followed by /v1/notes/, Item ▸ id and /done. Method: POST. ${key}`,
          ],
        },
        'Show Notification: Nothing more is waiting',
      ],
    },
    {
      id: 'control',
      name: 'Control Linux',
      steps: [
        ...start,
        'List: play, pause, next track, previous track, louder, quieter, mute, next slide, previous slide, picture of the screen. Keep only what you need, written exactly like this',
        'Choose from List: List',
        'Set Variable: name it Wanted, value Chosen Item',
        `Get Contents of URL: Orchard ▸ address, followed by /v1/control. ${key}`,
        'Set Variable: name it Answer, value Contents of URL',
        orMessage([]),
        `Get Contents of URL: Orchard ▸ address, followed by /v1/control. Method: POST. ${key}. Request Body: JSON with a Text “action” = Wanted and a Text “ticket” = Answer ▸ ticket`,
        'Set Variable: name it Answer, value Contents of URL',
        orMessage(['Show Notification: Answer ▸ result']),
      ],
    },
    {
      id: 'status',
      name: 'Linux Status',
      steps: [
        ...start,
        `Get Contents of URL: Orchard ▸ address, followed by /v1/status. ${key}`,
        'Set Variable: name it Answer, value Contents of URL',
        orMessage(['Show Result: Answer ▸ text']),
      ],
    },
  ]
}
