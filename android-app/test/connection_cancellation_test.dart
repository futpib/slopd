import 'dart:async';
import 'dart:io';

import 'package:flutter/material.dart';
import 'package:flutter_secure_storage/flutter_secure_storage.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:slopd_control/connections.dart';
import 'package:slopd_control/control.dart';
import 'package:slopd_control/dashboard.dart';

void main() {
  setUp(() => FlutterSecureStorage.setMockInitialValues({}));

  test(
    'cancel interrupts a stalled SSH banner and closes the socket',
    () async {
      final server = await ServerSocket.bind(InternetAddress.loopbackIPv4, 0);
      final accepted = Completer<Socket>();
      server.listen(accepted.complete);
      final cancellation = AuthenticationCancellation();
      final connection = SshControl.connect(
        Profile(
          name: 'Stalled',
          host: '127.0.0.1',
          port: server.port,
          user: 'test',
        ),
        (_, _) async => true,
        cancellation: cancellation,
      );
      final outcome = expectLater(
        connection,
        throwsA(isA<AuthenticationCancelled>()),
      );
      final socket = await accepted.future.timeout(const Duration(seconds: 3));
      final closed = socket.drain<void>();
      cancellation.cancel();
      await outcome.timeout(const Duration(seconds: 1));
      await closed.timeout(const Duration(seconds: 1));
      await socket.close();
      await server.close();
    },
  );

  testWidgets(
    'cancelled late connection cannot save or navigate over a retry',
    (tester) async {
      final attempts = <Completer<ControlApi>>[];
      final cancellations = <AuthenticationCancellation>[];
      final store = _DelayedStore();
      await tester.pumpWidget(
        MaterialApp(
          home: ConnectionsPage(
            store: store,
            connectControl:
                (profile, verify, {onAuthenticationRequest, cancellation}) {
                  cancellations.add(cancellation!);
                  final result = Completer<ControlApi>();
                  attempts.add(result);
                  return result.future;
                },
          ),
        ),
      );
      await tester.pumpAndSettle();
      await tester.tap(find.text('SSH'));
      final target = find.widgetWithText(TextField, 'Target');
      await tester.enterText(target, 'alice@server');
      await tester.tap(find.text('Connect'));
      await tester.pump();
      await tester.tap(find.text('Cancel connection'));
      await tester.pumpAndSettle();
      expect(cancellations.first.isCancelled, isTrue);
      expect(tester.widget<TextField>(target).controller!.text, 'alice@server');
      expect(
        tester.widget<TransportSelector>(find.byType(TransportSelector)).iroh,
        isFalse,
      );
      expect(
        find.text('Connection cancelled. Ready to retry.'),
        findsOneWidget,
      );
      await tester.tap(find.text('Connect'));
      await tester.pump();
      final late = _Control();
      attempts.first.complete(late);
      await tester.pump();
      expect(late.closed, isTrue);
      expect(store.saved, isEmpty);
      expect(find.byType(Dashboard), findsNothing);
      expect(find.text('Cancel connection'), findsOneWidget);
      await tester.tap(find.text('Cancel connection'));
      final second = _Control();
      attempts.last.complete(second);
      await tester.pumpAndSettle();
      expect(second.closed, isTrue);
      expect(store.saved, isEmpty);
      await tester.pumpWidget(const SizedBox.shrink());
    },
  );

  testWidgets(
    'dashboard paints before persistence and ignores stale cancel after completion',
    (tester) async {
      final store = _DelayedStore();
      final connected = Completer<ControlApi>();
      final api = _Control();
      await tester.pumpWidget(
        MaterialApp(
          home: ConnectionsPage(
            store: store,
            connectControl:
                (profile, verify, {onAuthenticationRequest, cancellation}) =>
                    connected.future,
          ),
        ),
      );
      await tester.pumpAndSettle();
      await tester.tap(find.text('SSH'));
      await tester.enterText(
        find.widgetWithText(TextField, 'Target'),
        'alice@server',
      );
      await tester.tap(find.text('Connect'));
      await tester.pump();
      final staleCancel = tester
          .widget<TextButton>(
            find.widgetWithText(TextButton, 'Cancel connection'),
          )
          .onPressed!;
      connected.complete(api);
      await tester.pumpAndSettle();
      expect(find.byType(Dashboard), findsOneWidget);
      expect(find.text('Agents · 0/0'), findsOneWidget);
      expect(store.writing, isTrue);
      expect(store.completion.isCompleted, isFalse);
      staleCancel();
      await tester.pump();
      expect(api.closed, isFalse);
      expect(find.byType(Dashboard), findsOneWidget);
      await tester.pageBack();
      await tester.pump();
      await tester.pump(const Duration(seconds: 1));
      expect(store.completion.isCompleted, isFalse);
      expect(api.closed, isTrue);
      expect(
        tester
            .widget<FilledButton>(find.widgetWithText(FilledButton, 'Connect'))
            .onPressed,
        isNotNull,
      );
      store.completion.complete();
      await tester.pumpAndSettle();
      expect(store.saved.single.host, 'server');
      expect(find.text('Connection cancelled. Ready to retry.'), findsNothing);
      expect(find.text('Connect'), findsOneWidget);
      expect(api.closed, isTrue);
      await tester.pumpWidget(const SizedBox.shrink());
    },
  );

  for (final fail in [false, true]) {
    testWidgets(
      'background profile saves preserve a newer connection (fail=$fail)',
      (tester) async {
        final store = _DelayedStore();
        final second = Completer<ControlApi>();
        final firstApi = _Control();
        final secondApi = _Control();
        await tester.pumpWidget(
          MaterialApp(
            home: ConnectionsPage(
              store: store,
              connectControl:
                  (
                    profile,
                    verify, {
                    onAuthenticationRequest,
                    cancellation,
                  }) async =>
                      profile.host == 'first' ? firstApi : await second.future,
            ),
          ),
        );
        await tester.pumpAndSettle();
        await tester.tap(find.text('SSH'));
        final target = find.widgetWithText(TextField, 'Target');
        await tester.enterText(target, 'alice@first');
        await tester.tap(find.text('Connect'));
        await tester.pumpAndSettle();
        expect(store.writeCalls, 1);
        await tester.pageBack();
        await tester.pumpAndSettle();
        expect(firstApi.closed, isTrue);
        await tester.enterText(target, 'alice@second');
        await tester.tap(find.text('Connect'));
        await tester.pump();
        if (fail) {
          store.completion.completeError(StateError('old save failed'));
          await tester.pump();
          expect(find.textContaining('old save failed'), findsNothing);
          expect(find.text('Cancel connection'), findsOneWidget);
        }
        second.complete(secondApi);
        await tester.pumpAndSettle();
        expect(find.byType(Dashboard), findsOneWidget);
        if (!fail) {
          expect(store.writeCalls, 1);
          store.completion.complete();
          await tester.pumpAndSettle();
        }
        expect(
          store.saved.map((p) => p.host),
          fail ? ['second'] : ['first', 'second'],
        );
        expect(store.writeCalls, 2);
        await tester.pageBack();
        await tester.pumpAndSettle();
        expect(find.textContaining('old save failed'), findsNothing);
        expect(find.text('Connect'), findsOneWidget);
        expect(secondApi.closed, isTrue);
        await tester.pumpWidget(const SizedBox.shrink());
      },
    );
  }
}

class _DelayedStore extends ProfileStore {
  final completion = Completer<void>();
  List<Profile> saved = [];
  bool writing = false;
  int writeCalls = 0;
  @override
  Future<List<Profile>> load() async => saved;
  @override
  Future<void> save(List<Profile> profiles) async {
    writing = true;
    writeCalls++;
    if (writeCalls == 1) await completion.future;
    saved = profiles;
  }
}

class _Control extends ControlApi {
  bool closed = false;
  @override
  Future<CommandResult> command(
    List<String> arguments, {
    Duration timeout = const Duration(seconds: 45),
  }) async => CommandResult(arguments.first == 'ps' ? '[]' : '{}', '', 0);
  @override
  Future<void> close() async => closed = true;
}
