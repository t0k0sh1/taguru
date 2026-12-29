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

import { DocumentRejected, type IngestOutcome } from "../ingest.js";
import { Diagnostic } from "./document.js";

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

  static stopsTheRun(error: unknown): boolean {
    return STOPS_THE_RUN.some((fatal) => error instanceof fatal);
  }

  costsOnlyTheDocument(error: unknown): boolean {
    if (IngestFailures.stopsTheRun(error)) {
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

export function failureAfterImport(
  source: string,
  outcome: IngestOutcome,
  error: { raised: unknown } | null,
): Diagnostic | null {
  const reason = error !== null ? failureMessage(error.raised) : outcome.embeddings_refresh_warning;
  if (reason === null) {
    return null;
  }
  return new Diagnostic({
    code: "unreadable",
    message: `imported, but a step after the import failed: ${reason}`,
    source,
  });
}
