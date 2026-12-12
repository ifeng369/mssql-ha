type Handler = (data: any) => void;
const listeners = new Map<string, Set<Handler>>();
export function emit(name: string, data: any) {
  const set = listeners.get(name);
  if (!set) return;
  for (const h of set) {
    try { h(data); } catch (e) { console.error('[bridge]', name, e); }
  }
}
export function on(name: string, handler: Handler): () => void {
  let set = listeners.get(name);
  if (!set) { set = new Set(); listeners.set(name, set); }
  set.add(handler);
  return () => { set?.delete(handler); };
}
