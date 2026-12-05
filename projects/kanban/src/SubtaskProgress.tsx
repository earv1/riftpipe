import { progressLabel, type SubtaskProgress } from "./subtasks.ts";

/** A card's subtask progress: a thin bar and "3/7", named "3 of 7 subtasks done". Shown on a
 *  board tile and by the card view's Subtasks heading. */
export function SubtaskProgressBar(props: { progress: SubtaskProgress }) {
  const pct = () => (props.progress.total ? Math.round((props.progress.done / props.progress.total) * 100) : 0);
  return (
    <span
      classList={{ "subtask-progress": true, complete: props.progress.done === props.progress.total }}
      role="img"
      aria-label={progressLabel(props.progress)}
      title={progressLabel(props.progress)}
    >
      <span class="subtask-bar" aria-hidden="true">
        <span class="subtask-bar-fill" style={{ width: `${pct()}%` }} />
      </span>
      <span class="subtask-count" aria-hidden="true">{props.progress.done}/{props.progress.total}</span>
    </span>
  );
}
