import '@testing-library/jest-dom/vitest';
import { cleanup } from '@testing-library/react';
import { afterEach, beforeEach, vi } from 'vitest';
import {
  registerPermissionChangedHandler,
  registerUnauthorizedHandler,
  resetApiClientStateForTest,
} from '../api/client';
import { resetModalStateForTest } from '../components/ModalDialog';
import { abortAllPrefetches } from '../utils/prefetch';

function createMemoryStorage(): Storage {
  const store = new Map<string, string>();
  return {
    get length() {
      return store.size;
    },
    key(index: number) {
      return Array.from(store.keys())[index] ?? null;
    },
    getItem(key: string) {
      return store.has(key) ? (store.get(key) ?? null) : null;
    },
    setItem(key: string, value: string) {
      store.set(String(key), String(value));
    },
    removeItem(key: string) {
      store.delete(String(key));
    },
    clear() {
      store.clear();
    },
  };
}

function isUsableStorage(candidate: unknown): candidate is Storage {
  if (!candidate || typeof candidate !== 'object') return false;
  const s = candidate as Partial<Storage>;
  return (
    typeof s.getItem === 'function' &&
    typeof s.setItem === 'function' &&
    typeof s.removeItem === 'function' &&
    typeof s.clear === 'function' &&
    typeof s.key === 'function'
  );
}

function ensureStorage(name: 'localStorage' | 'sessionStorage'): Storage {
  let winStorage: unknown;
  try {
    winStorage = typeof window !== 'undefined' ? window[name] : undefined;
  } catch {
    winStorage = undefined;
  }
  const storage = isUsableStorage(winStorage) ? winStorage : createMemoryStorage();
  Object.defineProperty(globalThis, name, {
    writable: true,
    configurable: true,
    value: storage,
  });
  if (typeof window !== 'undefined' && window[name] !== storage) {
    Object.defineProperty(window, name, {
      writable: true,
      configurable: true,
      value: storage,
    });
  }
  return storage;
}

function createDefaultMatchMedia(): typeof window.matchMedia {
  return (query: string): MediaQueryList => ({
    matches: false,
    media: query,
    onchange: null,
    addListener: () => {},
    removeListener: () => {},
    addEventListener: () => {},
    removeEventListener: () => {},
    dispatchEvent: () => false,
  });
}

class MockResizeObserver implements ResizeObserver {
  private readonly callback: ResizeObserverCallback;
  constructor(callback: ResizeObserverCallback) {
    this.callback = callback;
  }
  observe(): void {
    void this.callback;
  }
  unobserve(): void {}
  disconnect(): void {}
}

class MockIntersectionObserver implements IntersectionObserver {
  readonly root: Element | Document | null = null;
  readonly rootMargin: string = '0px';
  readonly scrollMargin: string = '0px';
  readonly thresholds: ReadonlyArray<number> = [0];
  private readonly callback: IntersectionObserverCallback;

  constructor(
    callback: IntersectionObserverCallback,
    options?: IntersectionObserverInit,
  ) {
    this.callback = callback;
    if (options?.root !== undefined) {
      this.root = options.root;
    }
    if (options?.rootMargin !== undefined) {
      this.rootMargin = options.rootMargin;
    }
    if (options && 'scrollMargin' in options && typeof options.scrollMargin === 'string') {
      this.scrollMargin = options.scrollMargin;
    }
    if (options?.threshold !== undefined) {
      this.thresholds = Array.isArray(options.threshold)
        ? options.threshold
        : [options.threshold];
    }
  }

  observe(): void {
    void this.callback;
  }
  unobserve(): void {}
  disconnect(): void {}
  takeRecords(): IntersectionObserverEntry[] {
    return [];
  }
}

function installClipboardMock(): void {
  if (typeof navigator === 'undefined') return;
  let clipboardText = '';
  Object.defineProperty(navigator, 'clipboard', {
    writable: true,
    configurable: true,
    value: {
      writeText: vi.fn(async (text: string) => {
        clipboardText = text;
      }),
      readText: vi.fn(async () => clipboardText),
    },
  });
}

function installBrowserPolyfills(): void {
  // Ensure localStorage/sessionStorage work reliably even under Node 25/26 stub warnings
  ensureStorage('localStorage');
  ensureStorage('sessionStorage');

  if (typeof window !== 'undefined') {
    if (typeof window.matchMedia !== 'function') {
      Object.defineProperty(window, 'matchMedia', {
        writable: true,
        configurable: true,
        value: createDefaultMatchMedia(),
      });
    }

    if (typeof window.scrollTo !== 'function') {
      Object.defineProperty(window, 'scrollTo', {
        writable: true,
        configurable: true,
        value: () => {},
      });
    }
  }

  if (typeof Element !== 'undefined' && typeof Element.prototype.scrollIntoView !== 'function') {
    Object.defineProperty(Element.prototype, 'scrollIntoView', {
      writable: true,
      configurable: true,
      value: () => {},
    });
  }

  if (typeof globalThis.ResizeObserver === 'undefined') {
    Object.defineProperty(globalThis, 'ResizeObserver', {
      writable: true,
      configurable: true,
      value: MockResizeObserver,
    });
  }

  if (typeof globalThis.IntersectionObserver === 'undefined') {
    Object.defineProperty(globalThis, 'IntersectionObserver', {
      writable: true,
      configurable: true,
      value: MockIntersectionObserver,
    });
  }

  installClipboardMock();
}

installBrowserPolyfills();

beforeEach(() => {
  ensureStorage('localStorage');
  ensureStorage('sessionStorage');
  installClipboardMock();
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
  abortAllPrefetches();
  resetApiClientStateForTest();
  resetModalStateForTest();
  registerUnauthorizedHandler(null);
  registerPermissionChangedHandler(null);

  if (typeof document !== 'undefined') {
    document.body.style.overflow = '';
    document.documentElement.classList.remove('dark');
  }

  try {
    if (isUsableStorage(globalThis.localStorage)) {
      globalThis.localStorage.clear();
    }
  } catch {
    // ignore stubbed/failing storage in negative tests
  }
  try {
    if (isUsableStorage(globalThis.sessionStorage)) {
      globalThis.sessionStorage.clear();
    }
  } catch {
    // ignore stubbed/failing storage in negative tests
  }

  if (typeof window !== 'undefined' && window.history?.replaceState) {
    try {
      window.history.replaceState(null, '', '/');
    } catch {
      // ignore
    }
  }
});
