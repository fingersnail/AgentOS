// The last underscore separates the nonempty type from its random 128-bit suffix.
export const objectIdText = /[\w-]+_[a-f0-9]{32}/;
export const objectId = new RegExp('^' + objectIdText.source + '$');
