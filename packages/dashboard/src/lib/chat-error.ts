export function chatErrorText(message: string): string {
  try {
    const { message: text, error } = JSON.parse(message);
    return [text, error?.message, error].find((value) => value && typeof value === "string") ?? message;
  } catch {
    return message || "Something went wrong.";
  }
}
