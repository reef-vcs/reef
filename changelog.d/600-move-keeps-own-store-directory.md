section: Fixed

- A `reef ws move` no longer drops every shared store of a workspace that replaced one store's link with a directory of its own (#600), as npm 11's `npm install` does, or the `rm` that `reef here` suggests before `npm ci`. The move keeps that directory, leaves that store out without marking the workspace `store-missing`, and mounts the other stores. To get the store back, remove the directory and run `reef ws move <id> --change @`. On fuse-overlayfs the move drops the directory with the rest of the upper layer, and the store mounts. No API revision.
