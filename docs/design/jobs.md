# Jobs and story map

The backbone is the user's journey, not the feature list. Each activity has
tasks underneath it. The questions are prompts for research, not requirements.

## Backbone

1. **Set up Swing**
2. **Create a container**
3. **Work in a container**
4. **Run an agent**
5. **Expose a server**
6. **Inspect and recover**
7. **Clean up**

## 1. Set up Swing

- Install or build the current prototype.
- Start the control plane.
- Authenticate with the startup token.
- Understand where data lives.
- Bootstrap the Nix store.
- Check that the sandbox prerequisites are available.

Questions: Is “bootstrap” understandable? Is the token exchange invisible after
the first open? Does the UI explain why the store is needed?

## 2. Create a container

- Choose a physical or virtual node.
- Create a container.
- Name it.
- Understand the isolation boundary.
- For a virtual node: build or select a disk image, boot it, wait for readiness.
- Recover from a failed image build or boot.

Questions: Is the physical/virtual choice clear at the moment it matters? Are
long operations visible? Can the user leave and come back?

## 3. Work in a container

- Open a terminal.
- Run a command.
- Browse and edit files.
- Find the workspace.
- See command output and exit status.
- Keep work while the container lives.

Questions: Is the terminal the obvious next step? Can users find the file
browser? Do they know what is writable?

## 4. Run an agent

- Ensure the host has a model key.
- Start the agent from the right container.
- Watch its terminal.
- Inspect its changes.
- Stop it.

Questions: Is the Agent action scoped and explained? Does the user understand
that the key stays host-side? Is the model access path visible in failures?

## 5. Expose a server

- Start an HTTP server in a container.
- Create an ingress route for its port.
- Open the one-time URL.
- Reopen the route later in the same browser.
- Understand that the route is local and authenticated.
- Remove the route.

Questions: Is “expose a server” clear, and when should the UI show the term
“ingress route”? Is the one-time URL behavior clear? What happens when the
server is not listening?

## 6. Inspect and recover

- Read the event/audit stream.
- Find the cause of a failed create, build, boot, or agent start.
- See logs for long-running jobs.
- Retry without losing context.
- Distinguish a host problem from a container problem.

Questions: Are errors persistent? Is the log tail enough? Does the UI explain
what to do next?

## 7. Clean up

- Destroy a container.
- Destroy a virtual node.
- Know what data disappears.
- See how much disk the data directory uses.
- Reclaim unused images, store paths, workspaces, and VM state.
- Stop the control plane.

Questions: Is the consequence of destroy explicit? Is the workspace loss
understood? Are ingress routes cleaned up with their container? Is disk usage
visible before the disk fills?

## Current gaps to validate

- No ingress UI yet; only the API exists.
- No live progress/log view for disk-image builds, VM boot, agent startup, or
  store bootstrap.
- The physical/virtual distinction is present as badges but not yet explained
  in context.
- Error boxes now persist until the next action, but recovery guidance is thin.
- The UI still uses some internal terms in labels and events; compare against
  [vocabulary.md](vocabulary.md).
