/** Join a workspace root with a workspace-relative file path. */
export function absolutePathFor(root: string, relative: string): string {
  if (root === "") return relative;
  const sep = root.includes("\\") ? "\\" : "/";
  return `${root.replace(/[\\/]+$/, "")}${sep}${relative.replace(/^[\\/]+/, "")}`;
}
