/**
 * The list of interactive tutorials: start one, resume it, or look at it again.
 */

import { useUIComponent } from "@qontinui/ui-bridge";
import { GraduationCap, HelpCircle, Star } from "lucide-react";

import { useTutorial, useTutorialProgress } from "@/contexts/TutorialContext";
import { getAccentColors } from "@/design-system";
import { guardedHandler } from "@/lib/ui-bridge/guardedHandler";
import type { Tutorial } from "@/types/tutorial";
import { textArg } from "../terminal/commands/parse";
import { TutorialCard } from "../tutorial/TutorialCard";
import { getFeaturedTutorials, getTutorialById, tutorials } from "../tutorial/data";
import { SectionHeader } from "./SectionHeader";

/** The component id the list's actions register under. */
export const TUTORIALS_COMPONENT_ID = "settings-tutorials";

const TUTORIAL_ID_SCHEMA = { tutorialId: "string" } as const;

export function TutorialsSettings() {
  const { openTutorial, restartTutorial, resetProgress } = useTutorial();
  const { isCompleted, isInProgress } = useTutorialProgress();

  const featured = getFeaturedTutorials();
  const others = tutorials.filter((t) => !featured.includes(t));

  useUIComponent({
    id: TUTORIALS_COMPONENT_ID,
    name: "Tutorials",
    description: "The list of interactive tutorials on the Settings page",
    actions: [
      {
        id: "list-tutorials",
        label: "List Tutorials",
        description: "Return the id, title and progress of every tutorial.",
        effect: "read",
        handler: () =>
          tutorials.map((t) => ({
            id: t.id,
            title: t.title,
            completed: isCompleted(t.id),
            inProgress: isInProgress(t.id),
          })),
      },
      {
        id: "start-tutorial",
        label: "Start Tutorial",
        description:
          "Open a tutorial where it was left, or at its first step when it is completed, and the page it is about. Ids come from list-tutorials.",
        paramSchema: TUTORIAL_ID_SCHEMA,
        // `write` — shows the tutorial, may change the page, and stores that it
        // was started. Closing it puts nothing else at stake.
        effect: "write",
        handler: guardedHandler("start-tutorial", TUTORIAL_ID_SCHEMA, (args) => {
          const id = textArg(args, "tutorialId");
          const tutorial = getTutorialById(id);
          if (!tutorial) throw new Error(`no tutorial with id "${id}"`);
          // As the card's buttons: Resume while it is in progress, Review Again once completed.
          if (isCompleted(id) && !isInProgress(id)) restartTutorial(tutorial);
          else openTutorial(tutorial);
          return { tutorialId: tutorial.id };
        }),
      },
    ],
  });

  const card = (tutorial: Tutorial, isFeatured: boolean) => (
    <TutorialCard
      key={tutorial.id}
      tutorial={tutorial}
      isCompleted={isCompleted(tutorial.id)}
      isInProgress={isInProgress(tutorial.id)}
      onStart={() => openTutorial(tutorial)}
      onResume={() => openTutorial(tutorial)}
      onRestart={() => restartTutorial(tutorial)}
      featured={isFeatured}
    />
  );

  return (
    <div className="space-y-6">
      <div className="flex items-start justify-between gap-4">
        <SectionHeader
          title="Tutorials"
          description="Step-by-step guides to help you master Qontinui Runner."
          icon={<GraduationCap />}
        />
        <button
          type="button"
          onClick={resetProgress}
          data-ui-bridge-id="settings.tutorials-reset-progress"
          className="shrink-0 text-xs text-muted-foreground hover:text-foreground transition-colors"
        >
          Reset progress
        </button>
      </div>

      <div className="space-y-3">
        <div className="flex items-center gap-2">
          <Star className={`w-4 h-4 ${getAccentColors("amber").text}`} />
          <h4 className="text-sm font-medium">Featured</h4>
        </div>
        <div
          className={`p-1 rounded-xl ${getAccentColors("amber").bg} border ${getAccentColors("amber").border}`}
        >
          <div className="bg-card rounded-lg">{featured.map((t) => card(t, true))}</div>
        </div>
      </div>

      <div className="space-y-3">
        <h4 className="text-sm font-medium text-muted-foreground">More tutorials</h4>
        <div className="space-y-4">{others.map((t) => card(t, false))}</div>
      </div>

      <div
        className={`${getAccentColors("blue").bg} border ${getAccentColors("blue").border} rounded-lg p-4`}
      >
        <div className="flex items-start gap-3">
          <HelpCircle className={`w-5 h-5 ${getAccentColors("blue").text} shrink-0 mt-0.5`} />
          <div>
            <h4 className={`font-medium ${getAccentColors("blue").text}`}>
              Tip: Keyboard Navigation
            </h4>
            <p className="text-sm text-muted-foreground mt-1">
              Use the arrow keys to navigate between tutorial steps. Press{" "}
              <kbd className="px-1.5 py-0.5 text-xs bg-muted border border-border rounded">
                Escape
              </kbd>{" "}
              to close the tutorial at any time.
            </p>
          </div>
        </div>
      </div>
    </div>
  );
}
