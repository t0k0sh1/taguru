import {
  AuthenticationError,
  ConflictError,
  IncompatibleServerError,
  NotFoundError,
  PayloadTooLargeError,
  PermissionDeniedError,
  RequestTimeoutError,
  StorageFullError,
  UnexpectedStatusError,
  ValidationError,
} from "taguru";

import { DocumentRejected } from "../ingest.js";

export const MAX_CONSECUTIVE_FAILURES = 5;

const STOPS_THE_RUN = [
  AuthenticationError,
  PermissionDeniedError,
  NotFoundError,
  IncompatibleServerError,
  StorageFullError,
  UnexpectedStatusError,
] as const;
const COSTS_ONLY_THE_DOCUMENT = [
  DocumentRejected,
  ValidationError,
  PayloadTooLargeError,
  ConflictError,
  RequestTimeoutError,
] as const;

export class IngestFailures {
  private streak = 0;

  imported(): void {
    this.streak = 0;
  }

  costsOnlyTheDocument(error: unknown): boolean {
    if (STOPS_THE_RUN.some((fatal) => error instanceof fatal)) {
      return false;
    }
    if (COSTS_ONLY_THE_DOCUMENT.some((scoped) => error instanceof scoped)) {
      return true;
    }
    this.streak += 1;
    return this.streak < MAX_CONSECUTIVE_FAILURES;
  }
}

export function failureMessage(error: unknown): string {
  if (error instanceof Error) {
    return error.message || error.name;
  }
  return String(error);
}
