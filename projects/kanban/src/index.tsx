/* @refresh reload */
import { render } from "solid-js/web";
import { App } from "./App.tsx";
import { installThemes } from "./themes.ts";
import { traceBoardOpen } from "./perfTrace.ts";

traceBoardOpen("app:entry");
installThemes(document, localStorage);
render(() => <App />, document.getElementById("root")!);
