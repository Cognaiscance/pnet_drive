# Drive actions

The server keeps a map of the drive. The map is the drive the user should have. The stored files are brought in line with the map. A folder that is still on a disk is not, by itself, a reason to put it back.

A client sends one notice for one thing that happened in its folder. It sends that same notice until the server answers that the map accepted it. The node accepting a datagram is not that answer. On startup the client applies the map before it watches for new changes. `plan_notices` is the watch step: it compares two snapshots taken while the client was running. It is not a comparison against an empty startup snapshot.

File bytes move only when the server asks the machine that has them. A hash the server already stores is not asked for again. Each path has a generation. A change, a delete, and a move name the generation the client last saw. A stale generation is rejected and the map stays as it is.

`drive-client` and `drive-server` use this map. The client sends one notice and retries it until the server accepts it. On startup it applies the server's answer before it watches. The first time a client runs, with no saved snapshot, it adopts the server's tree and does not upload the disk. After that it saves the accepted snapshot, and a later difference — including a delete while the program was stopped — is one notice.

The page lists the map. A file the server is still fetching is shown as loading and is not a download. The page refreshes on its own when the map changes, and an open folder stays open.

## File added

The client created a file. The notice names the path, the size, the SHA-256, and the device that has the bytes.

The parent folder must already be in the map. The path must be free. The map records the file at generation 1.

If the blob store already has that hash, or the file is empty, the server writes the path immediately and does not ask anyone. Otherwise it queues an ask to that device and leaves the path without bytes. A later delivery is stored only when the path, the device, the size, and the hash are the ones the server asked for. A wrong hash leaves the ask in the queue. Bytes that arrive after the path has left the map are not stored.

If that device no longer has the file, it tells the server. The ask is cancelled. A file that was never stored leaves the map. A change whose new bytes never arrived keeps the previous stored file, at the generation of the change, so a following delete still matches and moves those bytes to trash. A file that is still on disk with a different hash stays asked for, and the client sends a change for the new hash.

A repeat of the same notice does not ask twice and does not write a second file. A different notice that reuses the id is rejected. A file larger than 32 MiB is rejected. A second add of a path that is already a file is rejected; the client sends a change for that. An add onto a folder is rejected.

Other clients are told the path, the size, and the hash. They are not sent the bytes.

## File changed

The client wrote new bytes at a path that is already a file. The notice names the generation the client saw, the new size, the new hash, and the device.

The generation must match. The map then shows the new hash and the generation increases by one. The old bytes are not trash. If the server already has the new hash, it stores them. Otherwise it cancels any ask for the old hash and asks this device for the new one. The stored file keeps the previous bytes until that answer arrives. The same hash again does not ask and does not increase the generation.

Other clients that still have the old hash are told the new hash. They ask the server if they want the bytes.

## File removed

The client deleted a file. The generation must match, and the path must be a file.

A file the server has stored moves to trash with its path and its hash. A file that was only waiting to be fetched is dropped from the map, and the ask is cancelled. Nothing is put in trash, because the server never had the bytes. The path leaves the map. A later add is a new file, not a revival of the delete.

Other clients are told to delete that path.

## Folder added

The client created a folder. The parent must already be a folder. The path must be free. The map records the folder and the server creates it. There is no ask. Creating a folder that is already a folder does not create a second one. Creating a folder where a file is is rejected.

Other clients are told to create the folder.

## Folder removed

The client deleted a folder. This is one notice for the folder and everything under it. The generation is the folder's generation.

The map drops the folder and every path inside it in one step. Stored files under it move to trash, deepest first. Asks for files under it are cancelled, and those files are not trashed. The folders are then removed, deepest first. A client that still lists the folder is told to delete it. That listing does not put the folder back in the map.

A folder delete is not a file delete. Sending a file removal for a folder is rejected, and the reverse is rejected too.

## Moved

The client renamed or moved a file or a folder. The notice names the old path, the new path, and the generation of the old path.

The old path must be in the map at that generation. The new path must be free, must not be the old path, and must not be inside the old path. The parent of the new path must already be a folder.

The map moves the path. A folder move moves every path under it. A file the server has stored is written at the new path and removed at the old one. It is not trash, and it is not asked for again. An ask that was waiting is retargeted at the new path. There is not a second ask. The moved path's generation increases by one. Paths under a moved folder keep their generations.

Other clients that still have the old tree are told to move it. A client that never had it is told to create the new paths and may ask for the bytes.

A rename that also edits a file inside the tree is a delete of the old tree and an add of the new one, because the trees no longer match. Two identical files deleted and one file added with that same hash is not a move either. A copy, where the old path remains, is a file added. If the server already has the hash, the copy does not ask.

## Restored

The page, or a client, puts a trashed file back at its old path. This is not a fetch. The bytes are already in the blob store.

The path must be in trash and must be free in the map. If a parent folder is missing, it is created. If the path is taken, restore is refused and the trash entry stays. The map records the file as present. No device is asked.

Other clients are told the folder, if one was created, and the file.

## Sharing

Sharing stays on the servers. The client is not told, and a shared file is not written into `~/Drive`.

The page offers a contact next to each of this user's files and folders. The contact has to have accepted `drive-server`. A folder share covers the files stored under it. A file the server is still fetching is not sent until the bytes are stored. The page shows who a path is shared with, and unshare takes that grant back.

The owner's server sends one notice at a time to the contact's `drive-server`, and retries it until that server answers. The notice is the same kind the client sends for its own folder. The contact's server writes it into a separate map, one map per contact, and asks for any bytes it does not already have. Those blobs live in the same blob store as this user's files. Removing one copy leaves the blob while the other copy still names it.

Below this user's files, the page lists Shared. Each contact who is sharing something has a folder. A file still being fetched is marked loading. A stored file can be downloaded. Nothing in that section is offered back to the client.
