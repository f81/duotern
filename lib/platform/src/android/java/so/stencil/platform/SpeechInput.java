package so.stencil.platform;

import android.Manifest;
import android.app.Activity;
import android.content.ActivityNotFoundException;
import android.content.ComponentName;
import android.content.Context;
import android.content.Intent;
import android.content.ServiceConnection;
import android.content.pm.PackageManager;
import android.content.pm.ResolveInfo;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.os.Handler;
import android.os.IBinder;
import android.os.Looper;
import android.os.SystemClock;
import android.provider.Settings;
import android.speech.RecognitionListener;
import android.speech.RecognitionService;
import android.speech.RecognizerIntent;
import android.speech.SpeechRecognizer;
import android.util.Log;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;

/**
 * Speech to text for native code (speech.rs) through the recognizer app the user chose in
 * the system's settings, else the one installed. A recognizer stops at every pause; a
 * session here goes on until native code ends it, so it starts the recognizer again and
 * the words so far settle. UI thread only, except {@link #access}.
 */
final class SpeechInput implements RecognitionListener {
    private static final String TAG = "stencil";
    // What nativeSpeech reports.
    private static final int LISTENING = 0;
    private static final int LEVEL = 1;
    private static final int PARTIAL = 2;
    private static final int SETTLED = 3;
    private static final int ENDED = 4;
    // What access answers.
    private static final int READY = 0;
    private static final int NO_RECOGNIZER = 1;
    private static final int NO_MICROPHONE = 2;
    private static final int RECOGNIZER_NO_MICROPHONE = 3;
    /** requestPermissions' code (the activity's own are 1 to 4). */
    static final int PERMISSION_REQUEST = 5;
    /** Speech Services by Google, a recognizer every Play device can install. */
    private static final String GOOGLE = "com.google.android.tts";
    // How long the last words may take to settle once native code stopped listening.
    private static final long SETTLE_MS = 3000;
    // A recognizer that ends sooner than this without a word is not waiting for speech.
    private static final long REFUSED_MS = 300;
    private static final int MOST_REFUSALS = 5;
    // How long the system takes to let go of a recognizer app that ended, and how often
    // it is waited for.
    private static final long REVIVE_MS = 150;
    private static final int MOST_REVIVALS = 4;

    private final StencilActivity activity;
    private final Handler handler = new Handler(Looper.getMainLooper());
    private SpeechRecognizer recognizer;
    // Holds the recognizer app in the foreground state its microphone needs, when it is
    // not the system's own choice (whose service the system binds that way itself).
    private ServiceConnection hold;
    private Intent request;
    // The session native code numbered, which every report carries.
    private int session;
    // A session runs: LISTENING was or will be reported, ENDED was not.
    private boolean running;
    // Native code heard that the session listens.
    private boolean announced;
    // The recognizer is ready since it was last started: what it says before that is left
    // from the time before.
    private boolean ready;
    // Native code stopped it: what settles next is the last.
    private boolean stopping;
    // The words heard since the last settled ones.
    private String partial = "";
    // When the recognizer was last started, and how often it gave up at once since.
    private long startedAt;
    private int refusals;
    // How often the recognizer app was started anew since it last listened.
    private int revivals;
    // The session was started again after the recognizer refused it.
    private boolean restarted;
    // The user refused the microphone for good: only the settings page helps.
    private boolean refused;

    SpeechInput(StencilActivity activity) {
        this.activity = activity;
    }

    /** Whether the device can listen, or what is missing. Any thread. */
    int access() {
        ComponentName service = service();
        if (service == null) {
            return NO_RECOGNIZER;
        }
        if (activity.checkSelfPermission(Manifest.permission.RECORD_AUDIO)
                != PackageManager.PERMISSION_GRANTED) {
            return NO_MICROPHONE;
        }
        return activity.getPackageManager().checkPermission(
                Manifest.permission.RECORD_AUDIO, service.getPackageName())
                == PackageManager.PERMISSION_GRANTED ? READY : RECOGNIZER_NO_MICROPHONE;
    }

    /** Asks the user for what is missing. */
    void request() {
        switch (access()) {
            case NO_RECOGNIZER:
                open(new Intent(Intent.ACTION_VIEW, Uri.parse("market://details?id=" + GOOGLE)),
                        new Intent(Intent.ACTION_VIEW, Uri.parse(
                                "https://play.google.com/store/apps/details?id=" + GOOGLE)));
                break;
            case NO_MICROPHONE:
                if (refused) {
                    openDetails(activity.getPackageName());
                } else {
                    activity.requestPermissions(
                            new String[] {Manifest.permission.RECORD_AUDIO}, PERMISSION_REQUEST);
                }
                break;
            case RECOGNIZER_NO_MICROPHONE:
                ComponentName service = service();
                if (service != null) {
                    openDetails(service.getPackageName());
                }
                break;
            default:
                break;
        }
    }

    /** The user answered requestPermissions. */
    void answered(int[] results) {
        refused = results.length > 0 && results[0] != PackageManager.PERMISSION_GRANTED
                && !activity.shouldShowRequestPermissionRationale(
                        Manifest.permission.RECORD_AUDIO);
    }

    /** Starts session {@code number}, dropping one under way without a word. */
    void listen(int number, String language, String[] phrases) {
        handler.removeCallbacksAndMessages(null);
        if (running) {
            drop();
        }
        session = number;
        running = true;
        announced = false;
        stopping = false;
        partial = "";
        refusals = 0;
        revivals = 0;
        restarted = false;
        if (access() != READY) {
            end(SpeechRecognizer.ERROR_INSUFFICIENT_PERMISSIONS);
            return;
        }
        request = new Intent(RecognizerIntent.ACTION_RECOGNIZE_SPEECH)
                .putExtra(RecognizerIntent.EXTRA_LANGUAGE_MODEL,
                        RecognizerIntent.LANGUAGE_MODEL_FREE_FORM)
                .putExtra(RecognizerIntent.EXTRA_PARTIAL_RESULTS, true)
                .putExtra(RecognizerIntent.EXTRA_MAX_RESULTS, 5)
                .putExtra(RecognizerIntent.EXTRA_CALLING_PACKAGE, activity.getPackageName());
        if (language != null) {
            request.putExtra(RecognizerIntent.EXTRA_LANGUAGE, language);
        }
        if (Build.VERSION.SDK_INT >= 33) {
            request.putExtra(RecognizerIntent.EXTRA_ENABLE_FORMATTING,
                    RecognizerIntent.FORMATTING_OPTIMIZE_QUALITY);
            if (phrases.length > 0) {
                request.putStringArrayListExtra(RecognizerIntent.EXTRA_BIASING_STRINGS,
                        new ArrayList<>(Arrays.asList(phrases)));
            }
        }
        if (recognizer == null) {
            create();
        }
        start();
    }

    /** Ends the session: what was said settles ({@code keep}) or is dropped. */
    void stop(boolean keep) {
        if (!running) {
            return;
        }
        if (!keep || recognizer == null) {
            drop();
            end(0);
            return;
        }
        stopping = true;
        recognizer.stopListening();
        handler.postDelayed(this::settleLate, SETTLE_MS);
    }

    /** Lets go of the recognizer: the activity is going away or off screen. */
    void close() {
        if (running) {
            stop(false);
        }
        release();
    }

    /** The recognizer to use: the user's choice, else one installed; null without any. */
    private ComponentName service() {
        List<ResolveInfo> installed = activity.getPackageManager().queryIntentServices(
                new Intent(RecognitionService.SERVICE_INTERFACE), 0);
        ComponentName chosen = chosen();
        ComponentName first = null;
        ComponentName google = null;
        for (ResolveInfo info : installed) {
            ComponentName name =
                    new ComponentName(info.serviceInfo.packageName, info.serviceInfo.name);
            if (name.equals(chosen)) {
                return name;
            }
            if (first == null) {
                first = name;
            }
            if (google == null && GOOGLE.equals(name.getPackageName())) {
                google = name;
            }
        }
        return google != null ? google : first;
    }

    /** The recognizer chosen in the system's settings; null when none is. */
    private ComponentName chosen() {
        try {
            String name = Settings.Secure.getString(
                    activity.getContentResolver(), "voice_recognition_service");
            return name == null ? null : ComponentName.unflattenFromString(name);
        } catch (SecurityException e) {
            // A system that keeps the setting to itself: any installed one will do.
            return null;
        }
    }

    private void create() {
        ComponentName service = service();
        if (service.equals(chosen())) {
            recognizer = SpeechRecognizer.createSpeechRecognizer(activity);
        } else {
            // Without a choice the system has no recognizer of its own to start, and one
            // started by name records silence unless the app lends it its own state.
            recognizer = SpeechRecognizer.createSpeechRecognizer(activity, service);
            if (hold == null) {
                hold(service);
            }
        }
        recognizer.setRecognitionListener(this);
    }

    private void hold(ComponentName service) {
        hold = new ServiceConnection() {
            @Override
            public void onServiceConnected(ComponentName name, IBinder binder) {}

            @Override
            public void onServiceDisconnected(ComponentName name) {}
        };
        int flags = Context.BIND_AUTO_CREATE
                | (Build.VERSION.SDK_INT >= 29 ? Context.BIND_INCLUDE_CAPABILITIES : 0);
        activity.bindService(new Intent(RecognitionService.SERVICE_INTERFACE)
                .setComponent(service), hold, flags);
    }

    /**
     * Drops what the recognizer is at, and the recognizer: its service answers what was
     * canceled with an error some time later, which would end the next session.
     */
    private void drop() {
        if (recognizer != null) {
            recognizer.setRecognitionListener(null);
            recognizer.destroy();
            recognizer = null;
        }
    }

    private void release() {
        drop();
        if (hold != null) {
            activity.unbindService(hold);
            hold = null;
        }
    }

    private void start() {
        ready = false;
        startedAt = SystemClock.uptimeMillis();
        recognizer.startListening(request);
    }

    /** Reports {@code texts} settled, if there are any. */
    private void settle(List<String> texts) {
        partial = "";
        ArrayList<String> said = new ArrayList<>();
        if (texts != null) {
            for (String text : texts) {
                if (text != null && !text.trim().isEmpty()) {
                    said.add(text.trim());
                }
            }
        }
        if (!said.isEmpty()) {
            refusals = 0;
            StencilActivity.nativeSpeech(session, SETTLED, said.toArray(new String[0]), 0);
        }
    }

    /** The recognizer never settled the last words: what it heard of them stands. */
    private void settleLate() {
        drop();
        settle(Arrays.asList(partial));
        end(0);
    }

    private void end(int error) {
        handler.removeCallbacksAndMessages(null);
        running = false;
        if (error != 0) {
            Log.w(TAG, "speech recognition ended with error " + error);
        }
        StencilActivity.nativeSpeech(session, ENDED, null, error);
    }

    /** The recognizer came to a stop with nothing wrong: listens on, or ends. */
    private void next() {
        if (stopping) {
            end(0);
            return;
        }
        // One that gives up at once, over and over, would only spin.
        boolean atOnce = SystemClock.uptimeMillis() - startedAt < REFUSED_MS;
        refusals = atOnce ? refusals + 1 : 0;
        if (refusals > MOST_REFUSALS) {
            end(SpeechRecognizer.ERROR_CLIENT);
            return;
        }
        // Started from its own callback, some recognizers answer that they are busy.
        handler.postDelayed(() -> {
            if (running && !stopping) {
                start();
            } else if (running) {
                end(0);
            }
        }, atOnce ? 100 : 0);
    }

    @Override
    public void onReadyForSpeech(Bundle params) {
        ready = true;
        revivals = 0;
        if (running && !announced) {
            announced = true;
            StencilActivity.nativeSpeech(session, LISTENING, null, 0);
        }
    }

    @Override
    public void onRmsChanged(float db) {
        if (running) {
            // Recognizers report about -2 dB for silence and 10 dB for speech up close.
            int level = Math.round((db + 2) / 12 * 100);
            StencilActivity.nativeSpeech(session, LEVEL, null, Math.max(0, Math.min(100, level)));
        }
    }

    @Override
    public void onPartialResults(Bundle results) {
        List<String> texts = results.getStringArrayList(SpeechRecognizer.RESULTS_RECOGNITION);
        if (running && ready && texts != null && !texts.isEmpty() && !texts.get(0).isEmpty()) {
            partial = texts.get(0);
            StencilActivity.nativeSpeech(session, PARTIAL, new String[] {partial}, 0);
        }
    }

    @Override
    public void onResults(Bundle results) {
        if (running && ready) {
            settle(results.getStringArrayList(SpeechRecognizer.RESULTS_RECOGNITION));
            next();
        }
    }

    @Override
    public void onError(int error) {
        if (!running) {
            return;
        }
        // What was heard before it failed was still said.
        settle(Arrays.asList(partial));
        if (error == SpeechRecognizer.ERROR_CLIENT && !ready && !restarted) {
            // Some refuse a start that comes right after they were done.
            restarted = true;
            next();
            return;
        }
        switch (error) {
            case SpeechRecognizer.ERROR_NO_MATCH:
            case SpeechRecognizer.ERROR_SPEECH_TIMEOUT:
            case SpeechRecognizer.ERROR_RECOGNIZER_BUSY:
                next();
                break;
            case SpeechRecognizer.ERROR_SERVER_DISCONNECTED:
                // The system ended the recognizer app, as it does those in the background,
                // often since it last listened.
                release();
                if (stopping) {
                    end(0);
                } else if (++revivals > MOST_REVIVALS) {
                    end(error);
                } else {
                    handler.postDelayed(() -> {
                        // The recognizer app may have gone since.
                        if (access() != READY) {
                            end(error);
                            return;
                        }
                        create();
                        start();
                    }, REVIVE_MS);
                }
                break;
            default:
                // Its connection may be broken: the next session makes a new one.
                release();
                end(error);
                break;
        }
    }

    @Override
    public void onBeginningOfSpeech() {}

    @Override
    public void onBufferReceived(byte[] buffer) {}

    @Override
    public void onEndOfSpeech() {}

    @Override
    public void onEvent(int type, Bundle params) {}

    /** This app's, or the recognizer app's, page in the system's settings. */
    private void openDetails(String packageName) {
        open(new Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
                Uri.fromParts("package", packageName, null)), null);
    }

    private void open(Intent intent, Intent otherwise) {
        try {
            activity.startActivity(intent);
        } catch (ActivityNotFoundException e) {
            if (otherwise != null) {
                open(otherwise, null);
            } else {
                Log.w(TAG, "nothing opens " + intent, e);
            }
        }
    }
}
