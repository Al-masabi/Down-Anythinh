package org.anythinh.downloader;

import android.app.NativeActivity;
import android.content.Intent;
import android.net.Uri;
import android.os.Bundle;
import android.provider.DocumentsContract;
import java.io.FileInputStream;
import java.io.OutputStream;
import java.net.URLConnection;

/** Thin Android bridge; download and application logic remains in Rust. */
public final class AnythinhActivity extends NativeActivity {
    private static final int REQUEST_DIRECTORY = 8241;
    private native void nativeOnSafDirectorySelected(String uri);

    public boolean copyFileToTree(String treeUri, String sourcePath, String displayName) {
        try {
            Uri tree = Uri.parse(treeUri);
            String treeId = DocumentsContract.getTreeDocumentId(tree);
            Uri root = DocumentsContract.buildDocumentUriUsingTree(tree, treeId);
            String mime = URLConnection.guessContentTypeFromName(displayName);
            if (mime == null) mime = "application/octet-stream";
            Uri target = DocumentsContract.createDocument(getContentResolver(), root, mime, displayName);
            if (target == null) return false;
            try (FileInputStream input = new FileInputStream(sourcePath);
                 OutputStream output = getContentResolver().openOutputStream(target, "w")) {
                if (output == null) return false;
                byte[] buffer = new byte[64 * 1024];
                int count;
                while ((count = input.read(buffer)) != -1) output.write(buffer, 0, count);
                output.flush();
            }
            return true;
        } catch (Exception error) {
            return false;
        }
    }

    public void openDirectoryPicker() {
        Intent intent = new Intent(Intent.ACTION_OPEN_DOCUMENT_TREE);
        intent.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION
                | Intent.FLAG_GRANT_WRITE_URI_PERMISSION
                | Intent.FLAG_GRANT_PERSISTABLE_URI_PERMISSION);
        startActivityForResult(intent, REQUEST_DIRECTORY);
    }

    @Override
    protected void onActivityResult(int requestCode, int resultCode, Intent data) {
        super.onActivityResult(requestCode, resultCode, data);
        if (requestCode != REQUEST_DIRECTORY || resultCode != RESULT_OK || data == null) return;
        Uri tree = data.getData();
        if (tree == null) return;
        int permissions = data.getFlags() & (Intent.FLAG_GRANT_READ_URI_PERMISSION
                | Intent.FLAG_GRANT_WRITE_URI_PERMISSION);
        try {
            getContentResolver().takePersistableUriPermission(tree, permissions);
        } catch (SecurityException ignored) {
            // A transient grant can still be reported to Rust; persistence failure is
            // shown to the user there rather than crashing the activity.
        }
        nativeOnSafDirectorySelected(tree.toString());
    }
}
