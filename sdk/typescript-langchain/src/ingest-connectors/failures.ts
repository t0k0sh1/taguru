import {
  AuthenticationError,
  IncompatibleServerError,
  NotFoundError,
  PayloadTooLargeError,
  PermissionDeniedError,
  ValidationError,
} from "taguru";

import { DocumentRejected } from "../ingest.js";

export const MAX_CONSECUTIVE_FAILURES = 5;

const STOPS_THE_RUN = [
  AuthenticationError,
  PermissionDeniedError,
  NotFoundError,
  IncompatibleServerError,
] as const;
const COSTS_ONLY_THE_DOCUMENT = [DocumentRejected, ValidationError, PayloadTooLargeError] as const;

function kindOf(error: unknown): string {
  return error instanceof Error ? error.constructor.name : typeof error;
}

export class IngestFailures {
  private kind: string | null = null;
  private streak = 0;

  imported(): void {
    this.kind = null;
    this.streak = 0;
  }

  costsOnlyTheDocument(error: unknown): boolean {
    if (STOPS_THE_RUN.some((fatal) => error instanceof fatal)) {
      return false;
    }
    if (COSTS_ONLY_THE_DOCUMENT.some((scoped) => error instanceof scoped)) {
      return true;
    }
    const kind = kindOf(error);
    this.streak = kind === this.kind ? this.streak + 1 : 1;
    this.kind = kind;
    return this.streak < MAX_CONSECUTIVE_FAILURES;
  }
}

export function failureMessage(error: unknown): string {
  if (error instanceof Error) {
    return error.message || error.constructor.name;
  }
  return String(error);
}
