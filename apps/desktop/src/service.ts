import { invoke } from '@tauri-apps/api/core'
import { listen } from '@tauri-apps/api/event'
import { useEffect, useRef, useState } from 'react'
import type { Failure } from './bindings/Failure'
import type { FilePlace } from './bindings/FilePlace'
import type { Reply } from './bindings/Reply'
import type { Request } from './bindings/Request'
import type { Snapshot } from './bindings/Snapshot'

export type Service =
  | { state: 'connecting' }
  | { state: 'connected'; snapshot: Snapshot }
  | { state: 'lost'; message: string }

export function call(request: Request): Promise<Reply> {
  return invoke<Reply>('call', { request })
}

/** Resolves to null when the dialog was closed without a choice. */
export function chooseFolder(): Promise<string | null> {
  return invoke<string | null>('choose_folder')
}

/** Resolves to null when the dialog was closed without a choice. */
export function chooseFiles(many: boolean): Promise<string[] | null> {
  return invoke<string[] | null>('choose_files', { many })
}

/** Reports files that are dropped on the window, with the place in it. */
export function useDroppedFiles(take: (paths: string[], x: number, y: number) => void) {
  const latest = useRef(take)
  useEffect(() => {
    latest.current = take
  })
  useEffect(() => {
    const stop = listen<{ paths: string[]; position: { x: number; y: number } }>(
      'tauri://drag-drop',
      ({ payload: { paths, position } }) => {
        // GTK already counts in the units of the page, whatever the scale of the display.
        if (paths.length > 0) latest.current(paths, position.x, position.y)
      },
    )
    return () => {
      void stop.then((unlisten) => {
        unlisten()
      })
    }
  }, [])
}

/** Opens a saved original in another program, or shows it in the file manager. */
export function openSaved(archive: string, path: string, reveal: boolean): Promise<null> {
  return invoke<null>('open_saved', { archive, path, reveal })
}

/** Opens a file in another program, from a private copy if it is on a device. */
export function openFile(place: FilePlace, path: string, reveal: boolean): Promise<null> {
  return invoke<null>('open_file', { place, path, reveal })
}

/** Opens the page of a link from a phone. The service gives the link, not this window. */
export function openNote(id: string): Promise<null> {
  return invoke<null>('open_note', { id })
}

/** Reports the page that a shortcut or the tray asks for, also the one this window was started with. */
export function useWantedPage(show: (page: string) => void) {
  const latest = useRef(show)
  useEffect(() => {
    latest.current = show
  })
  useEffect(() => {
    const stop = listen<string>('page', (event) => {
      latest.current(event.payload)
    })
    void stop
      .then(() => invoke<string | null>('wanted_page'))
      .then((page) => {
        if (page) latest.current(page)
      })
    return () => {
      void stop.then((unlisten) => {
        unlisten()
      })
    }
  }, [])
}

/** Commands reject with a Failure, but the bridge itself can throw anything. */
export function failureText(error: unknown): string {
  if (typeof error === 'object' && error !== null && 'message' in error) {
    return (error as Failure).message
  }
  return String(error)
}

export function useService(): Service {
  const [service, setService] = useState<Service>({ state: 'connecting' })
  useEffect(() => {
    let active = true
    let heard = false
    const stop = listen<Service>('service', (event) => {
      heard = true
      if (active) setService(event.payload)
    })
    // Ask only after listening, so no change can fall in between.
    void stop
      .then(() => invoke<Service>('current'))
      .then((first) => {
        if (active && !heard) setService(first)
      })
    return () => {
      active = false
      void stop.then((unlisten) => {
        unlisten()
      })
    }
  }, [])
  return service
}
