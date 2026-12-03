import {
  Component,
  lazy,
  useCallback,
  useState,
  type ComponentType,
  type ReactNode,
} from "react";

/**
 * A lazily loaded component that can be asked for again. `lazy` keeps a
 * failed import for good, so trying again takes a new one.
 */
export function useReloadableLazy<P extends object>(
  load: () => Promise<{ default: ComponentType<P> }>,
) {
  const [component, setComponent] = useState(() => lazy(load));
  const reload = useCallback(() => setComponent(() => lazy(load)), [load]);
  return [component, reload] as const;
}

/**
 * What goes wrong below, a chunk that would not load included, takes down
 * only this part of the page. After an upgrade an open page asks for chunk
 * names the server no longer has.
 */
export class ChunkBoundary extends Component<
  {
    children: ReactNode;
    /** Before showing the children again. */
    onRetry: () => void;
    fallback: (retry: () => void) => ReactNode;
  },
  { failed: boolean }
> {
  state = { failed: false };

  static getDerivedStateFromError() {
    return { failed: true };
  }

  private retry = () => {
    this.props.onRetry();
    this.setState({ failed: false });
  };

  render() {
    return this.state.failed ? this.props.fallback(this.retry) : this.props.children;
  }
}
