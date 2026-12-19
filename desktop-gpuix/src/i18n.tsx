// SPDX-FileCopyrightText: 2026 Deltamod Community contributors
// SPDX-License-Identifier: EUPL-1.2
import { createContext, useContext, useMemo } from 'react';
import { translate, formatBytes } from './source-locales.mjs';
import { nativeMessage } from './native-messages.mjs';
import type { Locale } from './languages.mjs';
export const LanguageContext = createContext<Locale>('en');
export function useMessages() {
  const locale = useContext(LanguageContext);
  return useMemo(() => (key: string, values?: Record<string, string | number>) =>
    nativeMessage(locale, key, values) ?? translate(locale, key, values), [locale]);
}
export function useByteFormat() {
  const locale = useContext(LanguageContext);
  return useMemo(() => (bytes: number | null) => formatBytes(locale, bytes), [locale]);
}
