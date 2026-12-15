type Unlisten = () => void;

export async function listenThenStart(
  listen: () => Promise<Unlisten>,
  start: () => Promise<unknown>,
  isCancelled: () => boolean,
): Promise<Unlisten | null> {
  const unlisten = await listen();
  if (isCancelled()) {
    unlisten();
    return null;
  }
  try {
    await start();
  } catch (error) {
    unlisten();
    throw error;
  }
  if (isCancelled()) {
    unlisten();
    return null;
  }
  return unlisten;
}
