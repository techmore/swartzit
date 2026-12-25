declare const __SWARTZIT_VERSION__: string;

declare namespace App {
  interface Locals {
    sessionToken?: string;
    bible?: { enabled: boolean; communities: string[] };
  }
}
